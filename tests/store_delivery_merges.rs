//! Delivery merges (`store::delivery_merges`): the follow-up links the writer keeps (reverts
//! by commit or number, fix-forwards by file overlap, the seven-day window, one credit per
//! fix, release PRs left out), the outcomes the metrics read, and the migration's backfill,
//! on both backends.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::followups::{
    FOLLOWUP_WINDOW, FollowUp, FollowupKind, FollowupLink, MergedByKind, RevertMarks, revert_marks,
};
use axle::domain::{LinkKind, ProjectDelivery, ProjectId, SessionId, TaskId};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{DeliveryMergeFilter, DeliveryMergeHunkRange, DeliveryMergeWrite, Store};
use time::{Duration, OffsetDateTime, macros::datetime};

const T0: OffsetDateTime = datetime!(2026-11-01 12:00 UTC);
const REPO: &str = "o/r";

#[test]
fn base_hunk_json_collapses_repeated_exact_ranges() {
    let range = DeliveryMergeHunkRange {
        path: "src/a.rs".into(),
        start_line: 7,
        end_line: 8,
    };
    let text = axle::store::base_hunks_text(&[
        range.clone(),
        range.clone(),
        DeliveryMergeHunkRange {
            path: "src/a.rs".into(),
            start_line: 9,
            end_line: 9,
        },
    ]);
    let parsed: Vec<DeliveryMergeHunkRange> = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0], range);
}

store_matrix!(
    merge_hunk_ranges_roundtrip,
    |store: Arc<dyn Store>| async move {
        let files = vec!["src/a.rs".to_string()];
        let revert = revert_marks("change", None, REPO);
        let hunks = vec![
            DeliveryMergeHunkRange {
                path: "src/a.rs".into(),
                start_line: 4,
                end_line: 6,
            },
            // Repeated diff sections can report an exact range more than once.
            DeliveryMergeHunkRange {
                path: "src/a.rs".into(),
                start_line: 4,
                end_line: 6,
            },
            DeliveryMergeHunkRange {
                path: "src/a.rs".into(),
                start_line: 18,
                end_line: 18,
            },
        ];
        // The first observation records merge metadata before the commit patch is available.
        store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: REPO,
                number: 9001,
                title: "change",
                merge_sha: Some("abcdef01"),
                merged_at: T0,
                merged_by: Some(MergedByKind::Forge),
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &files,
                hunks: None,
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
        assert!(
            store
                .delivery_merge_hunks(REPO, 9001)
                .await
                .unwrap()
                .is_empty()
        );
        // An identical metadata retry with a now available patch must not take the
        // metadata-only early return and skip backfilling the ranges.
        store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: REPO,
                number: 9001,
                title: "change",
                merge_sha: Some("abcdef01"),
                merged_at: T0,
                merged_by: Some(MergedByKind::Forge),
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &files,
                hunks: Some(&hunks),
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
        assert_eq!(
            store.delivery_merge_hunks(REPO, 9001).await.unwrap(),
            vec![hunks[0].clone(), hunks[2].clone()]
        );
        // Replaying an identical snapshot remains idempotent.
        store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: REPO,
                number: 9001,
                title: "change",
                merge_sha: Some("abcdef01"),
                merged_at: T0,
                merged_by: Some(MergedByKind::Forge),
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &files,
                hunks: Some(&hunks),
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
        assert_eq!(
            store.delivery_merge_hunks(REPO, 9001).await.unwrap(),
            vec![hunks[0].clone(), hunks[2].clone()]
        );

        let replacement = vec![DeliveryMergeHunkRange {
            path: "src/a.rs".into(),
            start_line: 31,
            end_line: 33,
        }];
        store
            .record_delivery_merge(&DeliveryMergeWrite {
                repo: REPO,
                number: 9001,
                title: "change",
                merge_sha: Some("abcdef01"),
                merged_at: T0,
                merged_by: Some(MergedByKind::Forge),
                is_release: false,
                revert: &revert,
                body_read: false,
                files: &files,
                hunks: Some(&replacement),
                base_hunks: None,
                observed_at: None,
                additions: None,
                deletions: None,
                opened_at: None,
            })
            .await
            .unwrap();
        assert_eq!(
            store.delivery_merge_hunks(REPO, 9001).await.unwrap(),
            replacement
        );
    }
);

struct Pr<'a> {
    repo: &'a str,
    number: i64,
    at: OffsetDateTime,
    title: &'a str,
    body: Option<&'a str>,
    files: &'a [&'a str],
    release: bool,
    by: Option<MergedByKind>,
}

impl<'a> Pr<'a> {
    fn new(number: i64, at: OffsetDateTime, title: &'a str, files: &'a [&'a str]) -> Self {
        Pr {
            repo: REPO,
            number,
            at,
            title,
            body: None,
            files,
            release: false,
            by: Some(MergedByKind::Forge),
        }
    }
}

fn sha(number: i64) -> String {
    format!("{number:0>8}deadbeef")
}

async fn record(store: &dyn Store, pr: Pr<'_>) {
    let revert: RevertMarks = revert_marks(pr.title, pr.body, pr.repo);
    let files: Vec<String> = pr.files.iter().map(|s| s.to_string()).collect();
    let merge_sha = sha(pr.number);
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: pr.repo,
            number: pr.number,
            title: pr.title,
            merge_sha: Some(&merge_sha),
            merged_at: pr.at,
            merged_by: pr.by,
            is_release: pr.release,
            revert: &revert,
            body_read: pr.body.is_some(),
            files: &files,
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
}

async fn followup(store: &dyn Store, number: i64) -> Option<FollowUp> {
    store
        .delivery_merge(REPO, number)
        .await
        .unwrap()
        .expect("recorded")
        .followup
}

fn ff(of: i64) -> Option<FollowUp> {
    Some(FollowUp {
        of,
        kind: FollowupKind::FixForward,
        link: None,
    })
}

fn rv(of: i64) -> Option<FollowUp> {
    Some(FollowUp {
        of,
        kind: FollowupKind::Revert,
        link: None,
    })
}

fn all(since: OffsetDateTime, until: OffsetDateTime) -> DeliveryMergeFilter {
    DeliveryMergeFilter {
        project: None,
        since,
        until,
    }
}

store_matrix!(
    reverts_link_by_commit_or_number,
    |store: Arc<dyn Store>| async move {
        record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
        record(
            &*store,
            Pr::new(2, T0 + Duration::hours(1), "feat: b", &["src/b.rs"]),
        )
        .await;
        let body = format!("This reverts commit {}.", &sha(1)[..10]);
        let mut by_sha = Pr::new(3, T0 + Duration::days(1), "Undo a", &["src/a.rs"]);
        by_sha.body = Some(&body);
        record(&*store, by_sha).await;
        let mut by_number = Pr::new(
            4,
            T0 + Duration::hours(1) + FOLLOWUP_WINDOW,
            "Revert \"feat: b\"",
            &[],
        );
        by_number.body = Some("Reverts O/R#2");
        record(&*store, by_number).await;
        assert_eq!(followup(&*store, 3).await, rv(1));
        assert_eq!(
            followup(&*store, 4).await,
            rv(2),
            "seven days to the second counts"
        );
        let m = store.delivery_merge(REPO, 4).await.unwrap().unwrap();
        assert!(m.is_revert);
        assert_eq!(m.reverts_number, Some(2));
        // A day later is too late.
        let mut late = Pr::new(
            5,
            T0 + FOLLOWUP_WINDOW + Duration::days(1),
            "revert: a",
            &["src/a.rs"],
        );
        let late_body = format!("This reverts commit {}.", sha(1));
        late.body = Some(&late_body);
        record(&*store, late).await;
        assert_eq!(followup(&*store, 5).await, None);
        let out = store
            .delivery_merge_outcomes(&all(T0, T0 + Duration::hours(2)))
            .await
            .unwrap();
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|o| o.reverted && !o.fixed_forward));
    }
);

store_matrix!(
    fix_forward_credits_most_recent_overlap_once,
    |store: Arc<dyn Store>| async move {
        record(
            &*store,
            Pr::new(1, T0, "feat: a", &["src/a.rs", "src/b.rs"]),
        )
        .await;
        record(
            &*store,
            Pr::new(
                2,
                T0 + Duration::hours(1),
                "feat: b",
                &["src/b.rs", "Cargo.lock"],
            ),
        )
        .await;
        record(
            &*store,
            Pr::new(
                3,
                T0 + Duration::hours(2),
                "feat: c",
                &["src/c.rs", "Cargo.lock"],
            ),
        )
        .await;
        let mut release = Pr::new(4, T0 + Duration::hours(3), "chore: release", &["src/b.rs"]);
        release.release = true;
        record(&*store, release).await;
        record(
            &*store,
            Pr::new(
                5,
                T0 + Duration::days(1),
                "fix: b",
                &["src/b.rs", "src/a.rs", "Cargo.lock"],
            ),
        )
        .await;
        record(
            &*store,
            Pr::new(
                6,
                T0 + Duration::days(1),
                "Fix lockfile",
                &["Cargo.lock", "CHANGELOG.md"],
            ),
        )
        .await;
        record(
            &*store,
            Pr::new(7, T0 + Duration::days(2), "feat: more b", &["src/b.rs"]),
        )
        .await;
        assert_eq!(
            followup(&*store, 5).await,
            ff(2),
            "the most recent overlap, not the release"
        );
        assert_eq!(
            followup(&*store, 6).await,
            None,
            "lockfiles and the changelog do not count"
        );
        assert_eq!(followup(&*store, 7).await, None, "not a fix");
        // Window edge: exactly seven days after #7 counts, a microsecond later does not.
        record(
            &*store,
            Pr::new(
                8,
                T0 + Duration::days(2) + FOLLOWUP_WINDOW,
                "fix: b again",
                &["src/b.rs"],
            ),
        )
        .await;
        assert_eq!(followup(&*store, 8).await, ff(7));
        record(
            &*store,
            Pr::new(
                9,
                T0 + Duration::days(2) + FOLLOWUP_WINDOW + Duration::microseconds(1),
                "fix: c",
                &["src/c.rs"],
            ),
        )
        .await;
        assert_eq!(followup(&*store, 9).await, None);

        let out = store
            .delivery_merge_outcomes(&all(T0, T0 + Duration::days(1)))
            .await
            .unwrap();
        let numbers: Vec<i64> = out.iter().map(|o| o.number).collect();
        assert_eq!(numbers, [1, 2, 3], "release PRs are not merges");
        let fixed: Vec<i64> = out
            .iter()
            .filter(|o| o.fixed_forward)
            .map(|o| o.number)
            .collect();
        assert!(fixed.is_empty(), "a shared file alone is not counted");
    }
);

store_matrix!(earlier_merge_recorded_later_relinks, |store: Arc<
    dyn Store,
>| async move {
    record(
        &*store,
        Pr::new(2, T0 + Duration::days(1), "fix: a", &["src/a.rs"]),
    )
    .await;
    record(
        &*store,
        Pr::new(3, T0 + Duration::days(2), "fix: a again", &["src/a.rs"]),
    )
    .await;
    assert_eq!(followup(&*store, 2).await, None);
    assert_eq!(followup(&*store, 3).await, ff(2));
    record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
    assert_eq!(followup(&*store, 2).await, ff(1));
    assert_eq!(followup(&*store, 3).await, ff(2));
    // A later fix that overlaps a merge recorded afterwards between them moves its credit.
    record(
        &*store,
        Pr::new(
            4,
            T0 + Duration::days(1) + Duration::hours(12),
            "feat: a2",
            &["src/a.rs"],
        ),
    )
    .await;
    assert_eq!(followup(&*store, 3).await, ff(4));
    // Recording the same facts again changes nothing.
    record(
        &*store,
        Pr::new(
            4,
            T0 + Duration::days(1) + Duration::hours(12),
            "feat: a2",
            &["src/a.rs"],
        ),
    )
    .await;
    assert_eq!(followup(&*store, 3).await, ff(4));
});

store_matrix!(merger_kind_upgrades_from_forge_only, |store: Arc<
    dyn Store,
>| async move {
    record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
    let kind = |m: Option<axle::store::DeliveryMerge>| m.unwrap().merged_by_kind;
    assert_eq!(
        kind(store.delivery_merge(REPO, 1).await.unwrap()),
        MergedByKind::Forge
    );
    let mut ui = Pr::new(1, T0, "feat: a", &[]);
    ui.by = Some(MergedByKind::Ui);
    record(&*store, ui).await;
    let m = store.delivery_merge(REPO, 1).await.unwrap().unwrap();
    assert_eq!(m.merged_by_kind, MergedByKind::Ui);
    assert_eq!(
        m.files,
        ["src/a.rs"],
        "an empty file list keeps the stored files"
    );
    record(&*store, Pr::new(1, T0, "feat: a", &[])).await;
    assert_eq!(
        kind(store.delivery_merge(REPO, 1).await.unwrap()),
        MergedByKind::Ui
    );
});

/// One project with a task holding `REPO` PR `number`.
async fn tracked(store: &Arc<dyn Store>, number: i64) -> (ProjectId, TaskId) {
    tracked_at(store, number, T0, None).await
}

/// A task created at `at` (under `parent` when set) holding `REPO` PR `number`.
async fn tracked_at(
    store: &Arc<dyn Store>,
    number: i64,
    at: OffsetDateTime,
    parent: Option<TaskId>,
) -> (ProjectId, TaskId) {
    let clock = Arc::new(TestClock::new(at));
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/o/r".into()),
            host: "merges".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.as_ref().unwrap().id;
    let service = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::days(14),
        Duration::days(14),
        Duration::seconds(90),
    );
    let task = service
        .create(
            Caller::Human,
            NewTask {
                project_id: project,
                title: "tracked".into(),
                parent_id: parent,
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    DeliveryService::new(store.clone(), clock.clone())
        .link_pr(
            Caller::Human,
            task.id,
            &format!("https://github.com/{REPO}/pull/{number}"),
        )
        .await
        .unwrap();
    (project, task.id)
}

fn linked(of: i64, link: FollowupLink) -> Option<FollowUp> {
    Some(FollowUp {
        of,
        kind: FollowupKind::FixForward,
        link: Some(link),
    })
}

/// Whether merge `number` counts as fixed forward in the outcomes.
async fn counted(store: &dyn Store, number: i64) -> bool {
    store
        .delivery_merge_outcomes(&all(T0 - Duration::days(1), T0 + Duration::days(10)))
        .await
        .unwrap()
        .iter()
        .any(|o| o.number == number && o.fixed_forward)
}

store_matrix!(a_shared_hot_file_alone_is_not_counted, |store: Arc<
    dyn Store,
>| async move {
    record(&*store, Pr::new(1, T0, "feat: a", &["src/lib.rs"])).await;
    record(
        &*store,
        Pr::new(2, T0 + Duration::days(1), "fix: other", &["src/lib.rs"]),
    )
    .await;
    assert_eq!(followup(&*store, 2).await, ff(1), "a possible follow-up");
    assert!(!counted(&*store, 1).await);
});

store_matrix!(
    a_linked_follow_up_task_counts,
    |store: Arc<dyn Store>| async move {
        let (_, parent) = tracked_at(&store, 1, T0 - Duration::days(1), None).await;
        let (_, fix) = tracked_at(&store, 2, T0 + Duration::hours(1), None).await;
        tracked_at(&store, 3, T0 + Duration::hours(2), Some(parent)).await;
        TaskService::new(
            store.clone(),
            Arc::new(TestClock::new(T0 + Duration::hours(3))),
            Duration::days(14),
            Duration::days(14),
            Duration::seconds(90),
        )
        .relate(Caller::Human, fix, &[(parent, LinkKind::FollowUp)], &[])
        .await
        .unwrap();
        record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
        record(
            &*store,
            Pr::new(2, T0 + Duration::days(1), "fix: b", &["src/b.rs"]),
        )
        .await;
        assert_eq!(followup(&*store, 2).await, linked(1, FollowupLink::Task));
        assert!(counted(&*store, 1).await);
        // A subtask opened after the merge is a follow-up too, without a shared file.
        record(
            &*store,
            Pr::new(3, T0 + Duration::days(2), "fix: c", &["src/c.rs"]),
        )
        .await;
        assert_eq!(followup(&*store, 3).await, linked(1, FollowupLink::Task));
    }
);

store_matrix!(
    a_task_link_changed_after_both_merges_relinks,
    |store: Arc<dyn Store>| async move {
        let (_, parent) = tracked_at(&store, 1, T0 - Duration::days(1), None).await;
        let (_, fix) = tracked_at(&store, 2, T0 + Duration::hours(1), None).await;
        record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
        record(
            &*store,
            Pr::new(2, T0 + Duration::days(1), "fix: b", &["src/b.rs"]),
        )
        .await;
        assert_eq!(followup(&*store, 2).await, None);
        let later = T0 + Duration::days(2);
        let tasks = TaskService::new(
            store.clone(),
            Arc::new(TestClock::new(later)),
            Duration::days(14),
            Duration::days(14),
            Duration::seconds(90),
        );
        tasks
            .relate(Caller::Human, fix, &[(parent, LinkKind::FollowUp)], &[])
            .await
            .unwrap();
        assert_eq!(
            followup(&*store, 2).await,
            linked(1, FollowupLink::Task),
            "a link added after both merges counts"
        );
        assert!(counted(&*store, 1).await);
        tasks
            .relate(Caller::Human, fix, &[], &[parent])
            .await
            .unwrap();
        assert_eq!(
            followup(&*store, 2).await,
            None,
            "a removed link stops counting"
        );
        assert!(!counted(&*store, 1).await);
        // A subtask whose PR is linked after both merges counts; unlinking the PR un-counts it.
        let (_, child) = tracked_at(&store, 4, T0 + Duration::hours(2), Some(parent)).await;
        record(
            &*store,
            Pr::new(3, T0 + Duration::days(1), "fix: c", &["src/c.rs"]),
        )
        .await;
        assert_eq!(followup(&*store, 3).await, None);
        let url = format!("https://github.com/{REPO}/pull/3");
        DeliveryService::new(store.clone(), Arc::new(TestClock::new(later)))
            .link_pr(Caller::Human, child, &url)
            .await
            .unwrap();
        assert_eq!(followup(&*store, 3).await, linked(1, FollowupLink::Task));
        store
            .unlink_pr(child, &url, axle::domain::Actor::Human, None, later)
            .await
            .unwrap()
            .expect("unlinked");
        assert_eq!(followup(&*store, 3).await, None);
    }
);

store_matrix!(
    fixes_n_in_the_body_counts,
    |store: Arc<dyn Store>| async move {
        record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
        record(
            &*store,
            Pr::new(2, T0 + Duration::hours(1), "feat: b", &["src/a.rs"]),
        )
        .await;
        let mut fix = Pr::new(3, T0 + Duration::days(1), "fix: a", &["src/a.rs"]);
        fix.body = Some("Fixes #1");
        record(&*store, fix).await;
        assert_eq!(
            followup(&*store, 3).await,
            linked(1, FollowupLink::Body),
            "the named merge, not the most recent overlap"
        );
        assert!(counted(&*store, 1).await);
        assert!(!counted(&*store, 2).await);
        assert_eq!(
            store.delivery_merge(REPO, 3).await.unwrap().unwrap().refs,
            Some(vec![1])
        );
    }
);

store_matrix!(a_planned_subtask_is_not_a_follow_up, |store: Arc<
    dyn Store,
>| async move {
    let (_, parent) = tracked_at(&store, 1, T0 - Duration::days(1), None).await;
    tracked_at(&store, 2, T0 - Duration::hours(1), Some(parent)).await;
    record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
    record(
        &*store,
        Pr::new(2, T0 + Duration::days(1), "fix: a", &["src/a.rs"]),
    )
    .await;
    assert_eq!(
        followup(&*store, 2).await,
        None,
        "planned work follows up nothing, not even by a shared file"
    );
    assert!(!counted(&*store, 1).await);
});

store_matrix!(project_and_axle_merger_from_task, |store: Arc<
    dyn Store,
>| async move {
    let (project, task) = tracked(&store, 7).await;
    store
        .start_pr_merge(
            task,
            &axle::store::PendingPrMerge {
                pr_url: format!("https://github.com/{REPO}/pull/7"),
                uuid: "u1".into(),
                head_sha: "h".into(),
                method: axle::domain::MergeMethod::Squash,
            },
        )
        .await
        .unwrap();
    let mut seven = Pr::new(7, T0, "feat: tracked", &["src/a.rs"]);
    seven.by = None;
    record(&*store, seven).await;
    let mut eight = Pr::new(8, T0, "feat: untracked", &["src/b.rs"]);
    eight.by = None;
    record(&*store, eight).await;
    let m = store.delivery_merge(REPO, 7).await.unwrap().unwrap();
    assert_eq!(m.project_id, Some(project));
    assert_eq!(
        m.merged_by_kind,
        MergedByKind::Ui,
        "a pending task-page merge"
    );
    let m = store.delivery_merge(REPO, 8).await.unwrap().unwrap();
    assert_eq!(m.project_id, None);
    assert_eq!(m.merged_by_kind, MergedByKind::Forge);
    let out = store
        .delivery_merge_outcomes(&DeliveryMergeFilter {
            project: Some(project),
            since: T0 - Duration::days(1),
            until: T0 + Duration::days(1),
        })
        .await
        .unwrap();
    assert_eq!(out.iter().map(|o| o.number).collect::<Vec<_>>(), [7]);
});

store_matrix!(
    an_older_observation_is_ignored,
    |store: Arc<dyn Store>| async move {
        let write = |title: &'static str, at: OffsetDateTime| {
            let store = store.clone();
            async move {
                let files = vec!["src/a.rs".to_string()];
                let revert = RevertMarks::default();
                store
                    .record_delivery_merge(&DeliveryMergeWrite {
                        repo: REPO,
                        number: 11,
                        title,
                        merge_sha: None,
                        merged_at: T0,
                        merged_by: Some(MergedByKind::Forge),
                        is_release: false,
                        revert: &revert,
                        body_read: false,
                        files: &files,
                        hunks: None,
                        base_hunks: None,
                        observed_at: Some(at),
                        additions: None,
                        deletions: None,
                        opened_at: None,
                    })
                    .await
                    .unwrap();
            }
        };
        let title = |store: Arc<dyn Store>| async move {
            store.delivery_merge(REPO, 11).await.unwrap().unwrap().title
        };
        write("fix: newer", T0 + Duration::minutes(2)).await;
        write("feat: older", T0 + Duration::minutes(1)).await;
        assert_eq!(
            title(store.clone()).await,
            "fix: newer",
            "an older read is ignored"
        );
        write("fix: newest", T0 + Duration::minutes(3)).await;
        assert_eq!(title(store.clone()).await, "fix: newest");
    }
);

store_matrix!(an_edited_description_clears_revert_marks, |store: Arc<
    dyn Store,
>| async move {
    record(&*store, Pr::new(1, T0, "feat: a", &["src/a.rs"])).await;
    let body = format!("This reverts commit {}.", &sha(1)[..10]);
    let mut undo = Pr::new(2, T0 + Duration::hours(1), "Undo a", &["src/b.rs"]);
    undo.body = Some(&body);
    record(&*store, undo).await;
    assert_eq!(followup(&*store, 2).await, rv(1));
    let unread = Pr::new(2, T0 + Duration::hours(1), "Undo a", &["src/b.rs"]);
    record(&*store, unread).await;
    assert_eq!(
        followup(&*store, 2).await,
        rv(1),
        "a body not read keeps the marks"
    );
    let mut edited = Pr::new(2, T0 + Duration::hours(1), "Undo a", &["src/b.rs"]);
    edited.body = Some("Not a revert after all.");
    record(&*store, edited).await;
    assert_eq!(followup(&*store, 2).await, None);
});

store_matrix!(task_link_replaces_stored_project, |store: Arc<
    dyn Store,
>| async move {
    record(&*store, Pr::new(9, T0, "feat: later linked", &["src/a.rs"])).await;
    assert_eq!(
        store
            .delivery_merge(REPO, 9)
            .await
            .unwrap()
            .unwrap()
            .project_id,
        None
    );
    let (project, _) = tracked(&store, 9).await;
    let filtered = store
        .delivery_merge_outcomes(&DeliveryMergeFilter {
            project: Some(project),
            since: T0 - Duration::days(1),
            until: T0 + Duration::days(1),
        })
        .await
        .unwrap();
    assert_eq!(
        filtered.iter().map(|o| o.number).collect::<Vec<_>>(),
        [9],
        "counted in the task's project before the merge is read again"
    );
    record(&*store, Pr::new(9, T0, "feat: later linked", &["src/a.rs"])).await;
    assert_eq!(
        store
            .delivery_merge(REPO, 9)
            .await
            .unwrap()
            .unwrap()
            .project_id,
        Some(project),
        "the task's project once a task links the merge"
    );
});

/// The migration's backfill: merged PR snapshots into the default branch (with their
/// counted files) and merged PR rows no snapshot covers, fix-forwards linked as the writer
/// links them, release PRs flagged, reverts known by title. The database is migrated to
/// just before the delivery merges, seeded, then migrated the rest of the way.
mod backfill {
    use super::*;
    use common::RawDb;
    use common::bench::{Seeder, Sizes, id_of};

    const BEFORE: i64 = 202612131900;

    struct MigrationsUpTo(std::path::PathBuf);

    impl MigrationsUpTo {
        fn new(backend: &str, last: i64) -> Self {
            let dir = std::env::temp_dir().join(format!("axl-mig-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&dir).unwrap();
            let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("migrations")
                .join(backend);
            for entry in std::fs::read_dir(&src).unwrap() {
                let name = entry.unwrap().file_name().into_string().unwrap();
                let version: i64 = name.split('_').next().unwrap().parse().unwrap();
                if version <= last {
                    std::fs::copy(src.join(&name), dir.join(&name)).unwrap();
                }
            }
            Self(dir)
        }
    }

    impl Drop for MigrationsUpTo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn snapshot(
        number: i64,
        title: &str,
        source: &str,
        target: &str,
        merged_at: &str,
        files: &[&str],
    ) -> String {
        serde_json::json!({
            "change": {
                "number": number,
                "title": title,
                "source_branch": source,
                "target_branch": target,
                "default_branch": "main",
                "merged_at": merged_at,
                "merge_commit_sha": format!("sha{number}"),
                // `new <- old`: a rename, with its old path.
                "files": files.iter().map(|p| match p.split_once(" <- ") {
                    Some((path, old)) => serde_json::json!({"path": path, "previous_path": old}),
                    None => serde_json::json!({"path": p}),
                }).collect::<Vec<_>>(),
            }
        })
        .to_string()
    }

    async fn seed(raw: RawDb) {
        let token = axle::domain::TokenId::new();
        raw.execute_raw(&format!(
            "INSERT INTO tokens (id, label, hash, created_at)
             VALUES ('{token}', 'bench', 'hash-{token}', '2026-01-01T00:00:00.000000Z')"
        ))
        .await
        .unwrap();
        let s = Seeder::new(raw.clone(), token, Sizes::at(0.004)).await;
        s.base().await;
        s.tasks().await;
        let (scope, json) = if raw.is_sqlite() {
            let id = raw
                .text("SELECT id FROM scopes WHERE name = 'default'")
                .await;
            (format!("'{id}'"), "")
        } else {
            ("axl_current_scope()".to_string(), "::jsonb")
        };
        let rows = [
            (
                1,
                "open",
                snapshot(
                    1,
                    "feat: a",
                    "feat/a",
                    "main",
                    "2026-11-01T12:00:00Z",
                    &["src/a.rs", "Cargo.lock"],
                ),
            ),
            (
                2,
                "merged",
                snapshot(
                    2,
                    "fix: a",
                    "fix/a",
                    "main",
                    "2026-11-02T12:00:00Z",
                    &["src/a.rs"],
                ),
            ),
            (
                3,
                "merged",
                snapshot(
                    3,
                    "chore: release v1",
                    "release-plz-2026-11-02",
                    "main",
                    "2026-11-02T13:00:00Z",
                    &["src/a.rs"],
                ),
            ),
            (
                4,
                "merged",
                snapshot(
                    4,
                    "Fix: lockfile",
                    "fix/lock",
                    "main",
                    "2026-11-03T12:00:00Z",
                    &["Cargo.lock", "web/CHANGELOG.md"],
                ),
            ),
            (
                5,
                "merged",
                snapshot(
                    5,
                    "fix: late",
                    "fix/late",
                    "main",
                    "2026-11-20T12:00:00Z",
                    &["src/a.rs"],
                ),
            ),
            (
                6,
                "merged",
                snapshot(
                    6,
                    "feat: child",
                    "feat/child",
                    "feat/a",
                    "2026-11-01T13:00:00Z",
                    &["src/a.rs"],
                ),
            ),
            (
                8,
                "merged",
                snapshot(
                    8,
                    "Revert \"feat: a\"",
                    "revert-1",
                    "main",
                    "2026-11-02T13:30:00Z",
                    &["src/a.rs"],
                ),
            ),
            (
                11,
                "merged",
                snapshot(
                    11,
                    "refactor: move old",
                    "refactor/move",
                    "main",
                    "2026-11-05T12:00:00Z",
                    &["src/new.rs <- src/old.rs"],
                ),
            ),
            (
                12,
                "merged",
                snapshot(
                    12,
                    "fix: old",
                    "fix/old",
                    "main",
                    "2026-11-06T12:00:00Z",
                    &["src/old.rs"],
                ),
            ),
            (
                10,
                "merged",
                snapshot(
                    10,
                    "feat: a",
                    "feat/a",
                    "main",
                    "2026-11-01T12:00:00Z",
                    &["src/a.rs", "Cargo.lock"],
                ),
            ),
        ];
        for (number, state, snap) in rows {
            let snap = snap.replace('\'', "''");
            raw.execute_raw(&format!(
                "INSERT INTO pr_snapshots (scope_id, forge, host, repo_path, number, head_sha,
                     base_sha, state, draft, ci, merge_state, snapshot, credential, taken_at)
                 VALUES ({scope}, 'github', 'github.com', 'O/R', {number}, 'h{number}', 'b',
                         '{state}', FALSE, 'passing', 'clean', '{snap}'{json}, 'app',
                         '2026-11-21T00:00:00.000000Z')"
            ))
            .await
            .unwrap();
        }
        let (task, project) = (id_of(20, 0), id_of(1, 0));
        raw.execute_raw(&format!(
            "INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url, linked_by,
                 head_ref, base_ref, head_sha, title, state, merged_at, merge_commit_sha,
                 linked_at, default_branch)
             VALUES ({scope}, '{task}', '{project}', 'o/r', 9,
                     'https://github.com/o/r/pull/9', 'agent', 'fix/other', 'main', 'h9',
                     'fix: other', 'merged', '2026-11-04T12:00:00.000000Z', 'sha9',
                     '2026-11-04T00:00:00.000000Z', 'main')"
        ))
        .await
        .unwrap();
        raw.execute_raw(&format!(
            "INSERT INTO task_events (scope_id, id, task_id, kind, payload, created_at)
             VALUES ({scope}, '{}', '{task}', 'merged_from_ui', '{{\"number\": 9}}'{json},
                     '2026-11-04T12:00:00.000000Z')",
            uuid::Uuid::now_v7()
        ))
        .await
        .unwrap();
    }

    async fn check(store: Arc<dyn Store>) {
        let get = |n: i64| {
            let store = store.clone();
            async move { store.delivery_merge(REPO, n).await.unwrap() }
        };
        assert!(get(1).await.is_none(), "an open PR is no merge");
        assert!(
            get(6).await.is_none(),
            "a merge into another branch is not counted"
        );
        let first = get(10).await.unwrap();
        assert_eq!(first.files, ["src/a.rs"], "lockfiles are left out");
        assert_eq!(first.title, "feat: a");
        assert_eq!(first.merge_sha.as_deref(), Some("sha10"));
        assert_eq!(first.merged_at, datetime!(2026-11-01 12:00 UTC));
        assert_eq!(first.merged_by_kind, MergedByKind::Forge);
        assert_eq!(get(2).await.unwrap().followup, ff(10));
        let release = get(3).await.unwrap();
        assert!(release.is_release);
        assert_eq!(release.followup, None);
        assert_eq!(get(4).await.unwrap().followup, None);
        assert_eq!(get(5).await.unwrap().followup, None, "past the window");
        let revert = get(8).await.unwrap();
        assert!(revert.is_revert);
        assert_eq!(revert.followup, None, "no body to link it by");
        let row = get(9).await.unwrap();
        assert_eq!(row.project_id, Some(id_of(1, 0).into()));
        assert_eq!(row.merged_by_kind, MergedByKind::Ui);
        assert!(row.files.is_empty());
        let out = store
            .delivery_merge_outcomes(&all(T0 - Duration::days(1), T0 + Duration::days(30)))
            .await
            .unwrap();
        let numbers: Vec<i64> = out.iter().map(|o| o.number).collect();
        assert_eq!(numbers, [10, 2, 8, 4, 9, 11, 12, 5]);
        assert_eq!(
            get(11).await.unwrap().files,
            ["src/new.rs", "src/old.rs"],
            "a rename keeps its old path"
        );
        assert_eq!(get(12).await.unwrap().followup, ff(11));
        assert!(
            !out[0].fixed_forward,
            "a backfilled fix-forward shares a file only: possible, not counted"
        );
        // The writer agrees with the backfill: recording #2 again changes nothing.
        record(
            &*store,
            Pr::new(2, datetime!(2026-11-02 12:00 UTC), "fix: a", &["src/a.rs"]),
        )
        .await;
        assert_eq!(get(2).await.unwrap().followup, ff(10));
    }

    #[tokio::test]
    async fn sqlite() {
        let dir = MigrationsUpTo::new("sqlite", BEFORE);
        let file = common::sqlite_file();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(file.path())
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        sqlx::migrate::Migrator::new(dir.0.as_path())
            .await
            .unwrap()
            .run(&pool)
            .await
            .unwrap();
        let raw = RawDb::Sqlite(pool.clone());
        seed(raw.clone()).await;
        let store: Arc<dyn Store> = Arc::new(
            axle::store::sqlite::SqliteStore::from_pool(pool.clone())
                .await
                .unwrap(),
        );
        check(store).await;
        raw.close().await;
    }

    #[cfg(feature = "pg-tests")]
    #[tokio::test]
    async fn postgres() {
        let schema = common::pg_bare_schema().await;
        let dir = MigrationsUpTo::new("postgres", BEFORE);
        let path = dir.0.clone();
        let outcome = common::catch_body({
            let options = schema.options();
            async move {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(1)
                    .connect_with(options.clone())
                    .await
                    .unwrap();
                sqlx::migrate::Migrator::new(path.as_path())
                    .await
                    .unwrap()
                    .run(&pool)
                    .await
                    .unwrap();
                sqlx::query(
                    "SELECT set_config('axl.scope_id',
                        (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                )
                .execute(&pool)
                .await
                .unwrap();
                let raw = RawDb::Postgres(pool.clone());
                seed(raw.clone()).await;
                let store: Arc<dyn Store> = Arc::new(
                    axle::store::postgres::PostgresStore::from_pool(pool.clone())
                        .await
                        .unwrap(),
                );
                check(store).await;
                pool.close().await;
            }
        })
        .await;
        drop(dir);
        schema.drop().await;
        common::resume(outcome);
    }
}

// Axle's stack auto-merge is one `merge_stack` action keyed by one PR of the stack; every PR
// its `heads` list is Axle's merge, so an upper PR merged before the `auto_merged` audit is
// recorded is never counted as the owner's. A PR outside the run is not.
store_matrix!(a_stack_auto_merge_names_every_pr_it_merged, |store: Arc<
    dyn Store,
>| async move {
    use axle::store::{ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, PrKey};
    let key = PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: REPO.into(),
        number: 7,
    };
    let detail = serde_json::json!({
        "up_to": 8,
        "heads": [{"number": 7, "head": "a7"}, {"number": 8, "head": "a8"}],
        "evidence": [],
    });
    store
        .record_engine_action(&EngineActionWrite {
            key: &key,
            head_sha: "a7",
            rule: "auto_merge",
            task_id: None,
            decision: DecisionKind::Action,
            action_kind: Some("merge_stack"),
            idempotency_key: None,
            reason: "stack clear",
            mode: ActionMode::Live,
            outcome: ActionOutcome::Pending,
            error_class: None,
            credential: None,
            detail: &detail,
            now: T0,
            source: None,
        })
        .await
        .unwrap();
    for n in [7, 8, 9] {
        let mut pr = Pr::new(n, T0, "feat: stack", &["src/a.rs"]);
        pr.by = None;
        record(&*store, pr).await;
    }
    let kind = |n: i64| {
        let store = store.clone();
        async move {
            store
                .delivery_merge(REPO, n)
                .await
                .unwrap()
                .unwrap()
                .merged_by_kind
        }
    };
    assert_eq!(kind(7).await, MergedByKind::Auto, "the keyed PR");
    assert_eq!(kind(8).await, MergedByKind::Auto, "an upper PR of the run");
    assert_eq!(kind(9).await, MergedByKind::Forge, "outside the run");
});

// `delivery_followup_days` counts what `delivery_merge_outcomes` returns: for every window
// of whole days before `until`, the day sums equal `followups::count` over the outcomes,
// with merges exactly on a day boundary and a microsecond either side of one.
store_matrix!(
    followup_days_match_the_outcomes,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::followups::count;
        use axle::store::sum_days;
        let until = T0 + Duration::days(30) + Duration::microseconds(123_456);
        let files = [["src/a.rs"], ["src/b.rs"], ["src/c.rs"]];
        let titles: Vec<String> = (0..60).map(|n| format!("feat: {n}")).collect();
        let bodies: Vec<String> = (0..60).map(|n| format!("Reverts o/r#{}", n - 1)).collect();
        let fixes: Vec<String> = (0..60).map(|n| format!("Fixes #{}", n - 3)).collect();
        let reverts: Vec<String> = (0..60)
            .map(|n| format!("Revert \"feat: {}\"", n - 1))
            .collect();
        for n in 1..60i64 {
            // Oldest first, so each follow-up comes after what it follows up.
            let days = 29 - (n / 2);
            let nudge = match n % 4 {
                0 => Duration::ZERO,
                1 => Duration::microseconds(1),
                2 => Duration::microseconds(-1),
                _ => Duration::hours(5),
            };
            let at = until - Duration::days(days.max(0)) - nudge - Duration::microseconds(1);
            let f: &[&str] = &files[(n % 3) as usize];
            let mut pr = match n % 7 {
                3 => Pr::new(n, at, &reverts[n as usize], &[]),
                5 => Pr::new(n, at, "fix: overlap", f),
                _ => Pr::new(n, at, &titles[n as usize], f),
            };
            if n % 7 == 3 {
                pr.body = Some(&bodies[n as usize]);
            }
            // Every other fix names what it fixes; the rest share a file only.
            if n % 7 == 5 && n % 2 == 1 {
                pr.body = Some(&fixes[n as usize]);
            }
            pr.release = n % 11 == 0;
            record(&*store, pr).await;
        }
        let filter = DeliveryMergeFilter {
            project: None,
            since: until - Duration::days(31),
            until,
        };
        let outcomes = store.delivery_merge_outcomes(&filter).await.unwrap();
        assert!(outcomes.iter().any(|o| o.reverted));
        assert!(outcomes.iter().any(|o| o.fixed_forward));
        let mut merges = Vec::new();
        for n in 1..60 {
            merges.push(
                store
                    .delivery_merge(REPO, n)
                    .await
                    .unwrap()
                    .unwrap_or_else(|| panic!("missing merge {n}")),
            );
        }
        let days = store.delivery_followup_days(&filter).await.unwrap();
        for newer in 0..31 {
            for older in newer + 1..=31 {
                let (start, end) = (until - Duration::days(older), until - Duration::days(newer));
                let expected = count(&outcomes, start, end);
                let window_merges: Vec<_> = merges
                    .iter()
                    .filter(|m| !m.is_release && m.merged_at >= start && m.merged_at < end)
                    .collect();
                let expected_files =
                    window_merges.iter().filter(|m| !m.files.is_empty()).count() as i64;
                let expected_possible = window_merges
                    .iter()
                    .map(|target| {
                        merges
                            .iter()
                            .filter(|candidate| {
                                candidate.followup.is_some_and(|f| {
                                    f.of == target.number
                                        && f.kind
                                            == axle::delivery::followups::FollowupKind::FixForward
                                        && f.link.is_none()
                                })
                            })
                            .count() as i64
                    })
                    .sum::<i64>();
                let actual = sum_days(&days, newer, older);
                assert_eq!(
                    (
                        actual.merges,
                        actual.followed_up,
                        actual.reverted,
                        actual.fixed_forward,
                    ),
                    (
                        expected.merges,
                        expected.followed_up,
                        expected.reverted,
                        expected.fixed_forward,
                    ),
                    "days {newer}..{older}"
                );
                assert_eq!(
                    actual.file_records, expected_files,
                    "file records {newer}..{older}"
                );
                assert_eq!(
                    actual.possible_followups, expected_possible,
                    "possible follow-ups {newer}..{older}"
                );
            }
        }
        let none = DeliveryMergeFilter {
            project: Some(ProjectId::new()),
            ..filter
        };
        assert!(
            store
                .delivery_followup_days(&none)
                .await
                .unwrap()
                .is_empty()
        );
    }
);

// `delivery_followup_days` over a window with merges before it: a merge with files and its
// possible follow-up (a fix sharing a file, naming nothing) before `since` count for
// nothing; inside it, file records are the merges with files and the possible follow-ups
// those of the window's merges.
store_matrix!(
    followup_days_match_outcomes_with_files_and_old_possibles,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::followups::count;
        use axle::store::sum_days;
        let until = T0 + Duration::days(30);
        let since = until - Duration::days(10);
        let day = |d: i64| since + Duration::days(d);
        record(&*store, Pr::new(1, day(-5), "feat: old", &["src/a.rs"])).await;
        record(&*store, Pr::new(2, day(-4), "fix: overlap", &["src/a.rs"])).await;
        record(&*store, Pr::new(3, day(1), "feat: new", &["src/b.rs"])).await;
        record(&*store, Pr::new(4, day(2), "fix: overlap", &["src/b.rs"])).await;
        record(&*store, Pr::new(5, day(3), "feat: no files", &[])).await;
        let mut revert = Pr::new(6, day(4), "Revert \"feat: no files\"", &[]);
        revert.body = Some("Reverts o/r#5");
        record(&*store, revert).await;
        assert_eq!(followup(&*store, 2).await, ff(1));
        assert_eq!(followup(&*store, 4).await, ff(3));
        assert_eq!(followup(&*store, 6).await, rv(5));
        let filter = all(since, until);
        let expected = count(
            &store.delivery_merge_outcomes(&filter).await.unwrap(),
            since,
            until,
        );
        let days = store.delivery_followup_days(&filter).await.unwrap();
        let actual = sum_days(&days, 0, 10);
        assert_eq!(
            (
                actual.merges,
                actual.followed_up,
                actual.reverted,
                actual.fixed_forward,
                actual.fixed_by_hunk,
            ),
            (
                expected.merges,
                expected.followed_up,
                expected.reverted,
                expected.fixed_forward,
                expected.fixed_by_hunk,
            )
        );
        assert_eq!(actual.merges, 4, "{actual:?}");
        assert_eq!(actual.file_records, 2, "#3 and #4 have files: {actual:?}");
        assert_eq!(actual.possible_followups, 1, "#4 of #3 only: {actual:?}");
    }
);

/// Records a merge of one file with its new-side and base-side ranges (`None`: not read).
async fn record_ranges(
    store: &dyn Store,
    number: i64,
    at: OffsetDateTime,
    title: &str,
    path: &str,
    new: Option<(u32, u32)>,
    base: Option<(u32, u32)>,
) {
    let revert = revert_marks(title, None, REPO);
    let files = vec![path.to_string()];
    let range = |r: Option<(u32, u32)>| {
        r.map(|(start_line, end_line)| {
            vec![DeliveryMergeHunkRange {
                path: path.into(),
                start_line,
                end_line,
            }]
        })
    };
    let (new, base) = (range(new), range(base));
    let merge_sha = sha(number);
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: REPO,
            number,
            title,
            merge_sha: Some(&merge_sha),
            merged_at: at,
            merged_by: Some(MergedByKind::Forge),
            is_release: false,
            revert: &revert,
            body_read: false,
            files: &files,
            hunks: new.as_deref(),
            base_hunks: base.as_deref(),
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
}

// A fix whose base-side ranges overlap an earlier merge's new-side ranges in the same file
// is a hunk link, which counts; adjacent ranges and missing ranges leave a possible
// follow-up only, and ranges recorded later relink it.
store_matrix!(fix_forward_hunk_links, |store: Arc<dyn Store>| async move {
    let s = &*store;
    let day = Duration::days(1);
    let hunk = |of| {
        Some(FollowUp {
            of,
            kind: FollowupKind::FixForward,
            link: Some(FollowupLink::Hunk),
        })
    };
    record_ranges(
        s,
        1,
        T0,
        "feat: a",
        "src/a.rs",
        Some((10, 20)),
        Some((10, 12)),
    )
    .await;
    record_ranges(
        s,
        2,
        T0 + day,
        "fix: a",
        "src/a.rs",
        Some((20, 23)),
        Some((20, 22)),
    )
    .await;
    assert_eq!(followup(s, 2).await, hunk(1), "overlapping ranges");
    record_ranges(
        s,
        3,
        T0 + day * 2,
        "feat: b",
        "src/b.rs",
        Some((10, 20)),
        None,
    )
    .await;
    record_ranges(
        s,
        4,
        T0 + day * 3,
        "fix: b",
        "src/b.rs",
        None,
        Some((21, 25)),
    )
    .await;
    assert_eq!(
        followup(s, 4).await,
        ff(3),
        "adjacent ranges: possible only"
    );
    record_ranges(s, 5, T0 + day * 4, "feat: c", "src/c.rs", None, None).await;
    record_ranges(
        s,
        6,
        T0 + day * 5,
        "fix: c",
        "src/c.rs",
        None,
        Some((1, 100)),
    )
    .await;
    assert_eq!(followup(s, 6).await, ff(5), "the merge's ranges missing");
    record_ranges(
        s,
        7,
        T0 + day * 6,
        "feat: d",
        "src/d.rs",
        Some((1, 5)),
        None,
    )
    .await;
    record_ranges(s, 8, T0 + day * 6, "fix: d", "src/d.rs", None, None).await;
    assert_eq!(followup(s, 8).await, ff(7), "the fix's ranges missing");
    // The merge's patch read later relinks the fix.
    record_ranges(
        s,
        5,
        T0 + day * 4,
        "feat: c",
        "src/c.rs",
        Some((50, 60)),
        None,
    )
    .await;
    assert_eq!(followup(s, 6).await, hunk(5), "ranges recorded later");

    let filter = all(T0, T0 + day * 10);
    let outcomes = s.delivery_merge_outcomes(&filter).await.unwrap();
    let fixed: Vec<(i64, bool, bool)> = outcomes
        .iter()
        .filter(|o| o.fixed_forward || o.fixed_by_hunk)
        .map(|o| (o.number, o.fixed_forward, o.fixed_by_hunk))
        .collect();
    assert_eq!(fixed, [(1, true, true), (5, true, true)]);
    let days = s.delivery_followup_days(&filter).await.unwrap();
    let c = axle::store::sum_days(&days, 0, 10);
    assert_eq!(
        (c.fixed_forward, c.fixed_by_hunk, c.possible_followups),
        (2, 2, 2)
    );
});

/// A project resolved from `key` (`folder` set for a local one) whose delivery repo is
/// `repo`, so merges there are recorded as its own.
async fn project_with_repo(
    store: &Arc<dyn Store>,
    key: &str,
    folder: Option<&str>,
    repo: &str,
) -> ProjectId {
    let project = IdentityService::resolve(
        &**store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some(key.into()),
            host: "mac".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: folder.map(Into::into),
        },
    )
    .await
    .unwrap()
    .project
    .unwrap();
    let mut d = ProjectDelivery::defaults(&project, T0);
    d.repo = Some(repo.into());
    store.set_project_delivery(&d, None, None).await.unwrap();
    project.id
}

// The grouped read keys each merge by the project the filtered read would match it to
// (a merged project's merges under its survivor), and drops merges with no project.
store_matrix!(outcomes_by_project_match_the_filtered_read, |store: Arc<
    dyn Store,
>| async move {
    // Three projects: `a` holds its merges through a task's PR link, `b` and the local
    // `l` through their delivery repos; `l` is then merged into `a`.
    let (a, _) = tracked(&store, 1).await;
    tracked(&store, 2).await;
    let b = project_with_repo(&store, "github.com/o/b", None, "o/b").await;
    let l = project_with_repo(&store, "local/mac/l", Some("0123456789abcdef"), "o/l").await;
    let merges = [(REPO, 1), (REPO, 2), ("o/b", 3), ("o/l", 4), ("o/none", 5)];
    for (repo, n) in merges {
        let mut pr = Pr::new(n, T0 + Duration::hours(n), "feat: x", &["src/a.rs"]);
        pr.repo = repo;
        record(&*store, pr).await;
    }
    store.move_project(l, a, T0).await.unwrap();
    let (since, until) = (T0 - Duration::days(1), T0 + Duration::days(1));
    let grouped = store
        .delivery_merge_outcomes_by_project(since, until)
        .await
        .unwrap();
    let numbers = |p: ProjectId| {
        grouped
            .iter()
            .filter(|(q, _)| *q == p)
            .map(|(_, o)| o.number)
            .collect::<Vec<_>>()
    };
    assert_eq!(numbers(a), [1, 2, 4], "l's merge under a");
    assert_eq!(numbers(b), [3]);
    assert_eq!(grouped.len(), 4, "merge 5 has no project");
    for p in store.list_projects().await.unwrap() {
        let filtered = store
            .delivery_merge_outcomes(&DeliveryMergeFilter {
                project: Some(p.id),
                since,
                until,
            })
            .await
            .unwrap();
        let mine: Vec<_> = grouped
            .iter()
            .filter(|(q, _)| *q == p.id)
            .map(|(_, o)| o.clone())
            .collect();
        assert_eq!(mine, filtered, "project {}", p.key);
    }
    let days = |project| {
        let store = store.clone();
        async move {
            let rows = store
                .delivery_followup_days(&DeliveryMergeFilter {
                    project,
                    since,
                    until,
                })
                .await
                .unwrap();
            rows.iter().map(|day| day.counts.merges).sum::<i64>()
        }
    };
    assert_eq!(days(Some(a)).await, 3, "task-linked and aliased projects");
    assert_eq!(days(Some(b)).await, 1, "delivery repo project");
    assert_eq!(
        days(None).await,
        5,
        "all-project view keeps unassigned merge"
    );
});
