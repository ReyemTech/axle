//! Config files as settings layers in both stores: precedence, locks, gated changes waiting
//! for the owner in either direction, and a refused file keeping the last applied one.

use std::sync::Arc;

use axle::domain::ProjectId;
use axle::service::config_files::{Applied, FetchedFile, apply};
use axle::service::settings;
use axle::settings::{SettingError, SettingScope, Source};
use axle::store::Store;
use serde_json::json;
use time::macros::datetime;

const NOW: time::OffsetDateTime = datetime!(2026-12-21 9:00 UTC);

/// Applies `text` as the workspace's `axle.toml` (`project` `None`) or a project's
/// `.axle/config.toml`, at `commit`, with the commit as its blob SHA.
async fn push(
    store: &dyn Store,
    project: Option<ProjectId>,
    commit: &str,
    text: &str,
    trusted: bool,
) -> Applied {
    apply(
        store,
        NOW,
        &FetchedFile {
            project,
            commit,
            blob_sha: commit,
            text,
            trusted,
            fence: None,
        },
    )
    .await
    .unwrap()
}

async fn project(store: &dyn Store) -> ProjectId {
    let key = format!("github.com/acme/{}", ProjectId::new());
    store.upsert_project(&key, &key, NOW).await.unwrap().id
}

async fn value(
    store: &dyn Store,
    project: Option<ProjectId>,
    key: &str,
) -> (serde_json::Value, Source) {
    let e = settings::effective(store, project).await.unwrap();
    let e = e.get(key).unwrap();
    (e.value.clone(), e.source)
}

store_matrix!(config_files_layer_between_the_stored_rows, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    let p = project(s).await;
    let key = "work.stall_minutes";
    assert_eq!(value(s, Some(p), key).await.1, Source::Default);
    let ws = "version = 1\n[settings]\nwork.stall_minutes = 10\n";
    assert_eq!(
        push(s, None, "w1", ws, false).await,
        Applied::Applied { pending: 0 }
    );
    assert_eq!(
        value(s, Some(p), key).await,
        (json!(10), Source::WorkspaceRepo)
    );
    assert_eq!(
        value(s, None, key).await,
        (json!(10), Source::WorkspaceRepo)
    );
    let user = SettingScope::User;
    settings::set(s, NOW, user, key, &json!(20)).await.unwrap();
    assert_eq!(value(s, Some(p), key).await, (json!(20), Source::User));
    let repo = "version = 1\n[settings]\nwork.stall_minutes = 30\n";
    push(s, Some(p), "r1", repo, false).await;
    assert_eq!(value(s, Some(p), key).await, (json!(30), Source::RepoFile));
    // The repo file is that project's alone.
    assert_eq!(value(s, None, key).await, (json!(20), Source::User));
    assert_eq!(value(s, Some(ProjectId::new()), key).await.1, Source::User);
    settings::set(s, NOW, SettingScope::Project(p), key, &json!(40))
        .await
        .unwrap();
    assert_eq!(value(s, Some(p), key).await, (json!(40), Source::Project));
    // all_effective agrees, and a project with only a file gets its own entry.
    let q = project(s).await;
    push(s, Some(q), "r2", repo, false).await;
    let all = settings::all_effective(s).await.unwrap();
    assert_eq!(all.get(Some(p)).get(key).unwrap().value, json!(40));
    assert_eq!(all.get(Some(q)).get(key).unwrap().source, Source::RepoFile);
    assert_eq!(all.get(None).get(key).unwrap().value, json!(20));
    // Nothing was copied into the settings table.
    let rows = store.list_settings(user).await.unwrap();
    assert_eq!(rows.len(), 1);
    // The same blob again is a no-op.
    assert_eq!(
        push(s, Some(p), "r1", repo, false).await,
        Applied::Unchanged
    );
});

store_matrix!(
    a_workspace_lock_is_absolute,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        let key = "work.stall_minutes";
        settings::set(s, NOW, SettingScope::Project(p), key, &json!(40))
            .await
            .unwrap();
        push(
            s,
            Some(p),
            "r1",
            "version = 1\n[settings]\nwork.stall_minutes = 30\n",
            false,
        )
        .await;
        let ws =
            "version = 1\nlock = [\"work.stall_minutes\"]\n[settings]\nwork.stall_minutes = 10\n";
        // An untrusted workspace's lock waits like a gated key.
        assert_eq!(
            push(s, None, "w1", ws, false).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(value(s, Some(p), key).await.1, Source::Project);
        let open = store.open_pending_changes().await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].kind.as_str(), open[0].subject.as_str()),
            ("lock", "workspace/lock")
        );
        assert_eq!(open[0].to_value, Some(json!([key])));
        // The same blob again is a no-op until the binding trusts merges; then it applies:
        // the workspace value beats the owner, the repo and the project.
        assert_eq!(push(s, None, "w1", ws, false).await, Applied::Unchanged);
        assert_eq!(
            push(s, None, "w1", ws, true).await,
            Applied::Applied { pending: 0 }
        );
        assert_eq!(push(s, None, "w1", ws, true).await, Applied::Unchanged);
        let e = settings::effective(s, Some(p)).await.unwrap();
        let e = e.get(key).unwrap();
        assert_eq!(
            (e.value.clone(), e.source, e.locked),
            (json!(10), Source::WorkspaceRepo, true)
        );
        // The newer file superseded the open change.
        assert!(store.open_pending_changes().await.unwrap().is_empty());
        // A UI write to a locked key is refused, in either scope.
        for scope in [SettingScope::User, SettingScope::Project(p)] {
            let err = settings::set(s, NOW, scope, key, &json!(50))
                .await
                .unwrap_err();
            assert!(
                matches!(err, settings::SettingsError::Invalid(SettingError::Locked(k)) if k == key),
                "{err}"
            );
        }
        // Other keys are still writable.
        settings::set(
            s,
            NOW,
            SettingScope::User,
            "work.max_parallel_builds",
            &json!(3),
        )
        .await
        .unwrap();
    }
);

store_matrix!(
    a_gated_change_waits_either_way,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        let key = "review.max_rounds";
        let file = |n: u32| {
            format!(
                "version = 1\n[settings]\nreview.max_rounds = {n}\nwork.stall_minutes = {}\n",
                10 + n
            )
        };
        // Adding a gated key waits; the ungated key beside it applies.
        assert_eq!(
            push(s, Some(p), "c1", &file(3), false).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(value(s, Some(p), key).await.1, Source::Default);
        assert_eq!(value(s, Some(p), "work.stall_minutes").await.0, json!(13));
        let open = store.open_pending_changes().await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].subject, format!("{p}/{key}"));
        assert_eq!(
            (open[0].from_value.clone(), open[0].to_value.clone()),
            (None, Some(json!(3)))
        );
        // Trusted only counts for the workspace file: a repo's gated key still waits.
        assert_eq!(
            push(s, Some(p), "c1b", &format!("{}#\n", file(3)), true).await,
            Applied::Applied { pending: 1 }
        );
        // Once a gated value is in force (a trusted workspace), a looser and a tighter
        // change from an untrusted file both wait, and the old value stays.
        let ws = |n: u32| format!("version = 1\n[settings]\nreview.max_rounds = {n}\n");
        push(s, None, "w1", &ws(3), true).await;
        assert_eq!(value(s, None, key).await, (json!(3), Source::WorkspaceRepo));
        for (commit, n) in [("w2", 5), ("w3", 1)] {
            assert_eq!(
                push(s, None, commit, &ws(n), false).await,
                Applied::Applied { pending: 1 }
            );
            assert_eq!(value(s, None, key).await.0, json!(3), "{commit}");
            let open: Vec<_> = store
                .open_pending_changes()
                .await
                .unwrap()
                .into_iter()
                .filter(|c| c.subject == format!("workspace/{key}"))
                .collect();
            assert_eq!(open.len(), 1, "the newer file supersedes the older change");
            assert_eq!(
                (open[0].from_value.clone(), open[0].to_value.clone()),
                (Some(json!(3)), Some(json!(n)))
            );
        }
        // Removing the key is a change too.
        assert_eq!(
            push(s, None, "w4", "version = 1\n", false).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(value(s, None, key).await.0, json!(3));
    }
);

store_matrix!(a_refused_file_keeps_the_last_applied_one, |store: Arc<
    dyn Store,
>| async move {
    let s = store.as_ref();
    let p = project(s).await;
    let key = "work.stall_minutes";
    push(
        s,
        Some(p),
        "good",
        "version = 1\n[settings]\nwork.stall_minutes = 30\n",
        false,
    )
    .await;
    for (commit, bad, why) in [
        ("b1", "version = 1\n[settings\n", ""),
        (
            "b2",
            "version = 1\n[settings]\nwork.stall_minutes = 1\n",
            "work.stall_minutes",
        ),
        (
            "b3",
            "version = 1\n[settings]\nui.theme = \"dark\"\n",
            "never",
        ),
        (
            "b4",
            "version = 1\nlock = [\"work.stall_minutes\"]\n",
            "lock",
        ),
    ] {
        match push(s, Some(p), commit, bad, false).await {
            Applied::Refused(errors) => {
                assert!(
                    errors.iter().any(|e| e.contains(why)),
                    "{commit}: {errors:?}"
                );
            }
            other => panic!("{commit}: {other:?}"),
        }
        assert_eq!(
            value(s, Some(p), key).await,
            (json!(30), Source::RepoFile),
            "{commit}"
        );
    }
    let live = store.live_config_snapshots().await.unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].commit_sha, "good");
    // A good file after the refused ones applies.
    push(
        s,
        Some(p),
        "good2",
        "version = 1\n[settings]\nwork.stall_minutes = 31\n",
        false,
    )
    .await;
    assert_eq!(value(s, Some(p), key).await.0, json!(31));
});

store_matrix!(
    a_file_schedule_must_name_its_own_projects_job,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        let saved = store
            .create_standing_job(&axle::store::StandingJobDraft {
                id: axle::domain::StandingJobId::new(),
                project: p,
                name: "Standup",
                instructions: "Post the notes.",
                pin_host: None,
                pin_harness: None,
                sources: None,
                close_issue_on_cancel: false,
                now: NOW,
            })
            .await
            .unwrap();
        assert!(matches!(saved, axle::store::StandingJobWrite::Saved(_)));
        let file = |job: &str| {
            format!(
                "version = 1\n[settings.work.schedules.standup]\ntitle = \"Standup notes\"\n\
                 when = \"daily 09:00\"\njob = \"{job}\"\n"
            )
        };
        let key = "work.schedules";
        // A workspace-wide schedule may not name a project's job.
        match push(s, None, "w1", &file("Standup"), true).await {
            Applied::Refused(errors) => {
                assert!(errors[0].contains("belongs to one project"), "{errors:?}")
            }
            other => panic!("{other:?}"),
        }
        assert!(store.live_config_snapshots().await.unwrap().is_empty());
        // A project's file applies with its own job, and is refused naming one it lacks; the
        // good one stays.
        assert_eq!(
            push(s, Some(p), "r1", &file("Standup"), false).await,
            Applied::Applied { pending: 0 }
        );
        assert_eq!(value(s, Some(p), key).await.1, Source::RepoFile);
        match push(s, Some(p), "r2", &file("Nope"), false).await {
            Applied::Refused(errors) => assert!(errors[0].contains("does not have"), "{errors:?}"),
            other => panic!("{other:?}"),
        }
        let live = store.live_config_snapshots().await.unwrap();
        assert_eq!((live.len(), live[0].commit_sha.as_str()), (1, "r1"));
    }
);

store_matrix!(an_applied_snapshot_has_one_race_winner, |store: Arc<
    dyn Store,
>| async move {
    let snap = |commit: &str| axle::store::ConfigSnapshotWrite {
        id: uuid::Uuid::now_v7(),
        project_id: None,
        source_id: None,
        commit_sha: commit.into(),
        path: "axle.toml".into(),
        blob_sha: None,
        parsed_json: Some(json!({"settings": {}, "lock": []})),
        errors: json!([]),
        state: "applied".into(),
        created_at: NOW,
    };
    let pending = |snapshot: &axle::store::ConfigSnapshotWrite| axle::store::PendingChangeWrite {
        id: uuid::Uuid::now_v7(),
        kind: "setting".into(),
        subject: "workspace/review.max_rounds".into(),
        from_value: None,
        to_value: Some(json!(3)),
        snapshot_id: Some(snapshot.id),
        created_at: NOW,
    };
    // Two writers both computed against "nothing live": only the first is written.
    let (a, b) = (snap("a"), snap("b"));
    let first = store
        .apply_config_snapshot(&a, None, Some("workspace/"), &[pending(&a)], None)
        .await
        .unwrap();
    assert_eq!(first.map(|s| s.id), Some(a.id));
    let lost = store
        .apply_config_snapshot(&b, None, Some("workspace/"), &[pending(&b)], None)
        .await
        .unwrap();
    assert!(lost.is_none());
    let open = store.open_pending_changes().await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].snapshot_id, Some(a.id));
    // Recomputed against the winner, it is written and supersedes the winner's change.
    let c = snap("c");
    assert!(
        store
            .apply_config_snapshot(&c, Some(a.id), Some("workspace/"), &[pending(&c)], None)
            .await
            .unwrap()
            .is_some()
    );
    let open = store.open_pending_changes().await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].snapshot_id, Some(c.id));
    assert_eq!(
        store.live_config_snapshots().await.unwrap()[0].commit_sha,
        "c"
    );
});

store_matrix!(approving_a_change_puts_its_value_in_force, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::config_files::decide;
    let s = store.as_ref();
    let p = project(s).await;
    let key = "review.max_rounds";
    let file = "version = 1\n[settings]\nreview.max_rounds = 3\nwork.stall_minutes = 20\n";
    push(s, Some(p), "c1", file, false).await;
    let open = store.open_pending_changes().await.unwrap();
    assert_eq!(open.len(), 1);
    let id = open[0].id;
    assert_eq!(value(s, Some(p), key).await.1, Source::Default);
    let got = decide(s, NOW, id, true, "owner").await.unwrap().unwrap();
    assert_eq!(got.subject, format!("{p}/{key}"));
    assert_eq!(value(s, Some(p), key).await, (json!(3), Source::RepoFile));
    // The ungated value beside it stays, and the change is decided once.
    assert_eq!(value(s, Some(p), "work.stall_minutes").await.0, json!(20));
    assert!(store.open_pending_changes().await.unwrap().is_empty());
    assert!(decide(s, NOW, id, true, "owner").await.unwrap().is_none());
    assert!(decide(s, NOW, id, false, "owner").await.unwrap().is_none());
    // The same file again is a no-op: no change reopens.
    assert_eq!(
        push(s, Some(p), "c1", file, false).await,
        Applied::Unchanged
    );
    assert!(store.open_pending_changes().await.unwrap().is_empty());
    // Approving a removal drops the value.
    push(s, Some(p), "c2", "version = 1\n", false).await;
    let id = store.open_pending_changes().await.unwrap()[0].id;
    decide(s, NOW, id, true, "owner").await.unwrap().unwrap();
    assert_eq!(value(s, Some(p), key).await.1, Source::Default);
});

store_matrix!(rejecting_a_change_keeps_the_value_in_force, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::config_files::decide;
    let s = store.as_ref();
    let key = "review.max_rounds";
    let ws = |n: u32| format!("version = 1\n[settings]\nreview.max_rounds = {n}\n");
    push(s, None, "w1", &ws(3), true).await;
    push(s, None, "w2", &ws(5), false).await;
    let id = store.open_pending_changes().await.unwrap()[0].id;
    let got = decide(s, NOW, id, false, "owner").await.unwrap().unwrap();
    assert_eq!(got.state, "rejected");
    assert_eq!(got.decided_by.as_deref(), Some("owner"));
    assert_eq!(value(s, None, key).await, (json!(3), Source::WorkspaceRepo));
    assert!(store.open_pending_changes().await.unwrap().is_empty());
    assert!(decide(s, NOW, id, true, "owner").await.unwrap().is_none());
    assert_eq!(value(s, None, key).await.0, json!(3));
});

store_matrix!(
    an_approval_has_one_winner_against_the_live_snapshot,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        push(
            s,
            None,
            "w1",
            "version = 1\n[settings]\nreview.max_rounds = 3\n",
            false,
        )
        .await;
        let live = store.live_config_snapshots().await.unwrap()[0].clone();
        let id = store.open_pending_changes().await.unwrap()[0].id;
        let snap = |parsed: serde_json::Value| axle::store::ConfigSnapshotWrite {
            id: uuid::Uuid::now_v7(),
            project_id: None,
            source_id: None,
            commit_sha: "w1".into(),
            path: "axle.toml".into(),
            blob_sha: live.blob_sha.clone(),
            parsed_json: Some(parsed),
            errors: json!([]),
            state: "applied".into(),
            created_at: NOW,
        };
        let approved = snap(json!({"settings": {"review.max_rounds": 3}, "lock": []}));
        // A stale `replaces` writes nothing and leaves the change open.
        assert!(
            !store
                .approve_pending_change(id, "owner", &approved, uuid::Uuid::now_v7())
                .await
                .unwrap()
        );
        assert_eq!(store.open_pending_changes().await.unwrap().len(), 1);
        assert_eq!(store.live_config_snapshots().await.unwrap()[0].id, live.id);
        assert!(
            store
                .approve_pending_change(id, "owner", &approved, live.id)
                .await
                .unwrap()
        );
        assert_eq!(
            store.live_config_snapshots().await.unwrap()[0].id,
            approved.id
        );
        // A second approval of the same change is refused whole: no snapshot is written.
        let again = snap(json!({"settings": {}, "lock": []}));
        assert!(matches!(
            store
                .approve_pending_change(id, "owner", &again, approved.id)
                .await,
            Err(axle::store::StoreError::NotFound(_))
        ));
        assert_eq!(
            store.live_config_snapshots().await.unwrap()[0].id,
            approved.id
        );
    }
);

store_matrix!(
    the_newest_refused_file_is_a_file_error_until_one_applies,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        assert!(store.refused_config_snapshots().await.unwrap().is_empty());
        push(s, Some(p), "good", "version = 1\n", false).await;
        push(s, Some(p), "bad1", "version = 1\n[settings\n", false).await;
        push(s, Some(p), "bad2", "version = 1\n[settings\n#\n", false).await;
        push(s, None, "wgood", "version = 1\n", false).await;
        let refused = store.refused_config_snapshots().await.unwrap();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].commit_sha, "bad2");
        assert_eq!(refused[0].project_id, Some(p.as_uuid()));
        assert!(!refused[0].errors.as_array().unwrap().is_empty());
        // The live layer is still the good file.
        let live = store.live_config_snapshots().await.unwrap();
        assert!(live.iter().any(|l| l.commit_sha == "good"));
        // A fixed file clears the error.
        push(s, Some(p), "fixed", "version = 1\n#\n", false).await;
        assert!(store.refused_config_snapshots().await.unwrap().is_empty());
        // Approving an older file's change while a newer one is refused keeps the error.
        push(
            s,
            None,
            "w2",
            "version = 1\n[settings]\nreview.max_rounds = 3\n",
            false,
        )
        .await;
        push(s, None, "w3", "version = 1\n[settings\n", false).await;
        let id = store.open_pending_changes().await.unwrap()[0].id;
        axle::service::config_files::decide(s, NOW, id, true, "owner")
            .await
            .unwrap()
            .unwrap();
        let refused = store.refused_config_snapshots().await.unwrap();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].commit_sha, "w3");
        // Resetting to the applied commit clears it, and changes nothing in force.
        let revert = axle::service::config_files::apply(
            s,
            NOW,
            &FetchedFile {
                project: None,
                commit: "w2",
                blob_sha: "w2",
                text: "version = 1\n[settings]\nreview.max_rounds = 3\n",
                trusted: false,
                fence: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(revert, Applied::Unchanged);
        assert!(store.refused_config_snapshots().await.unwrap().is_empty());
        assert_eq!(value(s, None, "review.max_rounds").await.0, json!(3));
        assert!(store.open_pending_changes().await.unwrap().is_empty());
    }
);

store_matrix!(interleaved_approvals_both_stay_in_force, |store: Arc<
    dyn Store,
>| async move {
    use axle::service::config_files::decide;
    let s = store.as_ref();
    push(
        s,
        None,
        "w1",
        "version = 1\n[settings]\nreview.max_rounds = 3\nreview.local_rounds = 4\n",
        false,
    )
    .await;
    let open = store.open_pending_changes().await.unwrap();
    assert_eq!(open.len(), 2);
    let id = |key: &str| {
        open.iter()
            .find(|c| c.subject == format!("workspace/{key}"))
            .unwrap()
            .id
    };
    // The later-started approval commits first, with a clock ahead of the other's; the
    // earlier one then reads its snapshot and still writes after it.
    decide(
        s,
        NOW + time::Duration::seconds(10),
        id("review.local_rounds"),
        true,
        "owner",
    )
    .await
    .unwrap()
    .unwrap();
    decide(s, NOW, id("review.max_rounds"), true, "owner")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value(s, None, "review.max_rounds").await.0, json!(3));
    assert_eq!(value(s, None, "review.local_rounds").await.0, json!(4));
    let live = store.live_config_snapshots().await.unwrap();
    assert_eq!(live.len(), 1);
    assert!(live[0].created_at > NOW + time::Duration::seconds(10));
});

store_matrix!(
    a_recovery_displaces_a_refusal_stamped_by_a_clock_ahead,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let read = |commit: &'static str, text: &'static str, at: time::OffsetDateTime| async move {
            apply(
                s,
                at,
                &FetchedFile {
                    project: None,
                    commit,
                    blob_sha: commit,
                    text,
                    trusted: false,
                    fence: None,
                },
            )
            .await
            .unwrap()
        };
        let ahead = NOW + time::Duration::seconds(30);
        read("good", "version = 1\n", NOW).await;
        // A replica whose clock is ahead refuses a file; a later read on a slower clock
        // refuses another, then a fixed file applies.
        read("bad1", "version = 1\n[settings\n", ahead).await;
        read("bad2", "version = 1\n[settings\n#\n", NOW).await;
        let refused = store.refused_config_snapshots().await.unwrap();
        assert_eq!(
            refused[0].commit_sha, "bad2",
            "the later refusal is the one shown"
        );
        read("fixed", "version = 1\n#\n", NOW).await;
        assert!(store.refused_config_snapshots().await.unwrap().is_empty());
    }
);

/// Approves the open `extension_enable` change the way the Registry tab does for a file
/// that names only `local.*` rules: a copy of the live snapshot with the change's value.
async fn approve_extensions(store: &dyn Store, p: ProjectId) {
    let open = store.open_pending_changes().await.unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    let change = &open[0];
    assert_eq!(change.kind, "extension_enable");
    let live = store.live_config_snapshots().await.unwrap();
    let prev = live
        .iter()
        .find(|s| s.project_id == Some(p.as_uuid()))
        .unwrap();
    let mut parsed = prev.parsed_json.clone().unwrap();
    parsed["extensions"] = change.to_value.clone().unwrap();
    let review = axle::store::ExtensionConfigReviewWrite {
        pending_id: change.id,
        actor: "owner".into(),
        now: NOW,
        snapshot: axle::store::ConfigSnapshotWrite {
            id: uuid::Uuid::now_v7(),
            project_id: prev.project_id,
            source_id: prev.source_id,
            commit_sha: prev.commit_sha.clone(),
            path: prev.path.clone(),
            blob_sha: prev.blob_sha.clone(),
            parsed_json: Some(parsed),
            errors: json!([]),
            state: "applied".into(),
            created_at: prev.created_at + time::Duration::microseconds(1),
        },
        approvals: vec![],
        audits: vec![],
    };
    store
        .approve_extension_config_change(&review, prev.id)
        .await
        .unwrap();
}

/// The `live` flag of each rule `project_rules` hands the engine.
async fn local_modes(store: &dyn Store, p: ProjectId) -> Vec<(String, bool)> {
    let rules = axle::service::registry::rules::project_rules(store, p)
        .await
        .unwrap();
    rules
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap().to_string(),
                r["live"].as_bool().unwrap(),
            )
        })
        .collect()
}

fn local_file(live: bool, body: &str) -> String {
    format!(
        "version = 1\n[extensions]\nenable = [\"local.note\"]\n{}\n\
         [[extension]]\nname = \"local.note\"\nkind = \"rule\"\npermissions = [\"task.note\"]\n\
         when = {{ \"change.files\" = {{ gt = 1 }} }}\n\
         action = {{ kind = \"task.note\", body = \"{body}\" }}\n",
        if live { "live = [\"local.note\"]" } else { "" }
    )
}

store_matrix!(
    a_local_rule_goes_live_only_once_the_owner_approves,
    |store: Arc<dyn Store>| async move {
        let s = store.as_ref();
        let p = project(s).await;
        let shadow = || vec![("local.note".to_string(), false)];
        // Enabled, the rule runs in shadow.
        push(s, Some(p), "c1", &local_file(false, "x"), false).await;
        approve_extensions(s, p).await;
        assert_eq!(local_modes(s, p).await, shadow());
        // A merged `live` edit is a pending change; until it is approved the rule stays shadow.
        assert_eq!(
            push(s, Some(p), "c2", &local_file(true, "x"), false).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(local_modes(s, p).await, shadow());
        approve_extensions(s, p).await;
        assert_eq!(
            local_modes(s, p).await,
            vec![("local.note".to_string(), true)]
        );
        // An edit to the live rule's body waits for the owner again, and it runs in shadow
        // meanwhile.
        assert_eq!(
            push(s, Some(p), "c3", &local_file(true, "y"), false).await,
            Applied::Applied { pending: 1 }
        );
        assert_eq!(local_modes(s, p).await, shadow());
        approve_extensions(s, p).await;
        assert_eq!(
            local_modes(s, p).await,
            vec![("local.note".to_string(), true)]
        );
        // A `live` name that is not enabled refuses the whole file; the live rule stays live.
        let bad = local_file(true, "y").replace("enable = [\"local.note\"]", "enable = []");
        assert!(matches!(
            push(s, Some(p), "c4", &bad, false).await,
            Applied::Refused(_)
        ));
        assert_eq!(
            local_modes(s, p).await,
            vec![("local.note".to_string(), true)]
        );
    }
);
