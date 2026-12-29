//! The findings board's store (`store::knowledge`, step 1): a post with the same project, kind
//! and fold key folds into the open note and keeps the replaced values as history; racing
//! posts leave one open note; a `failed` note supersedes the `patch_summary` it contradicts;
//! curation steps are guarded and recorded; keyword, tag and path filters; embeddings.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{AgentId, Eligibility, FindingId, ProjectId, SessionId, TaskId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    FindingAction, FindingEmbeddingWrite, FindingEventKind, FindingFilter, FindingKind,
    FindingStatus, FindingStatusChange, NewProjectFinding, Store,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-18 9:00 UTC);

struct Env {
    store: Arc<dyn Store>,
    project: ProjectId,
    agent: AgentId,
    task: TaskId,
}

async fn resolve(
    store: &Arc<dyn Store>,
    clock: &TestClock,
    key: &str,
    folder: Option<&str>,
) -> Resolved {
    IdentityService::resolve(
        &**store,
        clock,
        IdentityInput {
            project_key: Some(key.into()),
            folder: folder.map(str::to_string),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap()
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let me = resolve(&store, &clock, "github.com/acme/findings", None).await;
        let project = me.project.as_ref().unwrap().id;
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let task = tasks
            .create(
                Caller::Agent(&me),
                NewTask {
                    project_id: project,
                    title: "learn something".into(),
                    eligibility: Eligibility::default(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id;
        Self {
            store,
            project,
            agent: me.agent.id,
            task,
        }
    }

    fn filter(&self) -> FindingFilter<'static> {
        FindingFilter {
            project: self.project,
            kind: None,
            status: None,
            include_closed: false,
            task: None,
            tags: &[],
            paths: &[],
            query: None,
            no_docs: false,
            fold_key: None,
            limit: 50,
        }
    }
}

/// The ids `list_findings` returns for `f`, in order.
async fn list_ids(store: &dyn Store, f: FindingFilter<'_>) -> Vec<FindingId> {
    store
        .list_findings(&f)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.id)
        .collect()
}

fn strings(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

/// A note by `agent` on `project` at `T0 + minutes`.
fn note<'a>(
    env: &Env,
    kind: FindingKind,
    title: &'a str,
    paths: &'a [String],
    symbol: Option<&'a str>,
    minutes: i64,
) -> NewProjectFinding<'a> {
    NewProjectFinding {
        id: FindingId::new(),
        project: env.project,
        kind,
        title,
        body: "",
        evidence: None,
        paths,
        symbol,
        task: None,
        tags: &[],
        author: Some(env.agent),
        now: T0 + Duration::minutes(minutes),
        guard_since: None,
    }
}

store_matrix!(a_fold_keeps_one_row_and_its_history, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let paths = strings(&["./src/store/mod.rs", "src/b.rs"]);
    let first = env
        .store
        .post_finding(&NewProjectFinding {
            body: "first body",
            evidence: Some("#12"),
            task: Some(env.task),
            ..note(
                &env,
                FindingKind::Fact,
                "Box::pin big futures",
                &paths,
                Some("open_store"),
                0,
            )
        })
        .await
        .unwrap();
    assert!(!first.folded);
    let f = &first.finding;
    assert_eq!(f.fold_key.as_deref(), Some("src/store/mod.rs#open_store"));
    assert_eq!(f.paths, strings(&["src/store/mod.rs", "src/b.rs"]));
    assert_eq!(f.status, FindingStatus::Open);
    assert_eq!(f.author, Some(env.agent));

    let same = strings(&["src/store/mod.rs"]);
    let tags = strings(&["ci"]);
    let second = env
        .store
        .post_finding(&NewProjectFinding {
            body: "second body",
            tags: &tags,
            ..note(
                &env,
                FindingKind::Fact,
                "Box::pin large futures",
                &same,
                Some("open_store"),
                5,
            )
        })
        .await
        .unwrap();
    assert!(second.folded);
    assert_eq!(second.finding.id, f.id);
    assert_eq!(second.finding.title, "Box::pin large futures");
    assert_eq!(second.finding.tags, tags);
    // A fold without a task keeps the note's task; created_at stays, updated_at moves.
    assert_eq!(second.finding.task, Some(env.task));
    assert_eq!(second.finding.created_at, T0);
    assert_eq!(second.finding.updated_at, T0 + Duration::minutes(5));

    // Another kind, or no symbol, never folds into it.
    let other = env
        .store
        .post_finding(&note(
            &env,
            FindingKind::Suggestion,
            "x",
            &same,
            Some("open_store"),
            6,
        ))
        .await
        .unwrap();
    assert!(!other.folded);
    let loose = env
        .store
        .post_finding(&note(&env, FindingKind::Fact, "y", &same, None, 7))
        .await
        .unwrap();
    assert!(!loose.folded);
    assert_eq!(loose.finding.fold_key, None);

    let (got, events) = env.store.get_finding(f.id).await.unwrap().unwrap();
    assert_eq!(got, second.finding);
    let kinds: Vec<_> = events.iter().map(|e| (e.seq, e.event)).collect();
    assert_eq!(
        kinds,
        vec![(1, FindingEventKind::Posted), (2, FindingEventKind::Folded)]
    );
    let prev = events[1].previous.as_ref().unwrap();
    assert_eq!(prev["title"], "Box::pin big futures");
    assert_eq!(prev["body"], "first body");
    assert_eq!(prev["evidence"], "#12");
    assert_eq!(events[1].agent, Some(env.agent));
    assert_eq!(events[1].at, T0 + Duration::minutes(5));
    assert_eq!(
        env.store.list_findings(&env.filter()).await.unwrap().len(),
        3
    );
    assert!(
        env.store
            .get_finding(FindingId::new())
            .await
            .unwrap()
            .is_none()
    );
});

store_matrix!(
    racing_posts_leave_one_open_note,
    |store: Arc<dyn Store>| async move {
        let env = Arc::new(Env::new(store).await);
        let paths = Arc::new(strings(&["src/hook/mod.rs"]));
        let mut joins = Vec::new();
        for i in 0..8 {
            let (env, paths) = (env.clone(), paths.clone());
            joins.push(tokio::spawn(async move {
                let title = format!("race {i}");
                env.store
                    .post_finding(&note(
                        &env,
                        FindingKind::Failed,
                        &title,
                        &paths,
                        Some("run"),
                        i,
                    ))
                    .await
                    .unwrap()
            }));
        }
        let mut ids = Vec::new();
        for j in joins {
            ids.push(j.await.unwrap().finding.id);
        }
        ids.dedup();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let all = env.store.list_findings(&env.filter()).await.unwrap();
        assert_eq!(all.len(), 1);
        let (_, events) = env.store.get_finding(all[0].id).await.unwrap().unwrap();
        assert_eq!(events.len(), 8);
        assert_eq!(events[0].event, FindingEventKind::Posted);
        assert!(
            events[1..]
                .iter()
                .all(|e| e.event == FindingEventKind::Folded)
        );
    }
);

store_matrix!(failed_supersedes_the_patch_summary, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let paths = strings(&["src/wake.rs"]);
    let patch = env
        .store
        .post_finding(&NewProjectFinding {
            evidence: Some("abc1234"),
            ..note(
                &env,
                FindingKind::PatchSummary,
                "retry the wake",
                &paths,
                Some("send"),
                0,
            )
        })
        .await
        .unwrap()
        .finding;
    // Another fold key's patch summary stays open.
    let elsewhere = strings(&["src/other.rs"]);
    let kept = env
        .store
        .post_finding(&note(
            &env,
            FindingKind::PatchSummary,
            "k",
            &elsewhere,
            Some("send"),
            1,
        ))
        .await
        .unwrap()
        .finding;
    let failed = env
        .store
        .post_finding(&note(
            &env,
            FindingKind::Failed,
            "retry did not help",
            &paths,
            Some("send"),
            2,
        ))
        .await
        .unwrap();
    assert_eq!(failed.superseded, vec![patch.id]);
    let (old, events) = env.store.get_finding(patch.id).await.unwrap().unwrap();
    assert_eq!(old.status, FindingStatus::Superseded);
    assert_eq!(old.superseded_by, Some(failed.finding.id));
    assert_eq!(events.last().unwrap().event, FindingEventKind::Superseded);
    assert_eq!(
        env.store
            .get_finding(kept.id)
            .await
            .unwrap()
            .unwrap()
            .0
            .status,
        FindingStatus::Open
    );
    // Open only by default; the superseded note is still readable with include_closed.
    let open = env.store.list_findings(&env.filter()).await.unwrap();
    assert_eq!(open.len(), 2);
    let all = env
        .store
        .list_findings(&FindingFilter {
            include_closed: true,
            ..env.filter()
        })
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    let superseded = env
        .store
        .list_findings(&FindingFilter {
            status: Some(FindingStatus::Superseded),
            ..env.filter()
        })
        .await
        .unwrap();
    assert_eq!(
        superseded.iter().map(|f| f.id).collect::<Vec<_>>(),
        vec![patch.id]
    );
    // A new patch summary for the same key starts a new open note.
    let again = env
        .store
        .post_finding(&note(
            &env,
            FindingKind::PatchSummary,
            "v2",
            &paths,
            Some("send"),
            3,
        ))
        .await
        .unwrap();
    assert!(!again.folded);
});

store_matrix!(curation_steps_are_guarded_and_recorded, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let id = env
        .store
        .post_finding(&note(&env, FindingKind::Fact, "a", &[], None, 0))
        .await
        .unwrap()
        .finding
        .id;
    let step = |action, agent| FindingStatusChange {
        id,
        action,
        reason: None,
        agent,
        now: T0 + Duration::minutes(1),
    };
    let s = &env.store;
    assert!(
        !s.set_finding_status(&step(FindingAction::Unpin, None))
            .await
            .unwrap()
    );
    assert!(
        s.set_finding_status(&step(FindingAction::Pin, Some(env.agent)))
            .await
            .unwrap()
    );
    assert!(
        !s.set_finding_status(&step(FindingAction::Pin, None))
            .await
            .unwrap()
    );
    assert!(
        s.set_finding_status(&step(FindingAction::Resolve, None))
            .await
            .unwrap()
    );
    assert!(
        !s.set_finding_status(&step(FindingAction::Resolve, None))
            .await
            .unwrap()
    );
    assert!(
        s.set_finding_status(&step(FindingAction::Unpin, None))
            .await
            .unwrap()
    );
    assert!(
        s.set_finding_status(&step(FindingAction::Archive, None))
            .await
            .unwrap()
    );
    assert!(
        !s.set_finding_status(&step(FindingAction::Archive, None))
            .await
            .unwrap()
    );
    let missing = FindingStatusChange {
        id: FindingId::new(),
        ..step(FindingAction::Pin, None)
    };
    assert!(!s.set_finding_status(&missing).await.unwrap());

    let (f, events) = s.get_finding(id).await.unwrap().unwrap();
    assert_eq!(f.status, FindingStatus::Archived);
    assert!(!f.pinned);
    // Curation is history, not an edit: the text's updated_at stays.
    assert_eq!(f.updated_at, T0);
    let kinds: Vec<_> = events.iter().map(|e| e.event).collect();
    assert_eq!(
        kinds,
        vec![
            FindingEventKind::Posted,
            FindingEventKind::Pinned,
            FindingEventKind::Resolved,
            FindingEventKind::Unpinned,
            FindingEventKind::Archived,
        ]
    );
    assert_eq!(events[1].agent, Some(env.agent));
    assert_eq!(events[2].previous.as_ref().unwrap()["status"], "open");
    assert_eq!(events[4].previous.as_ref().unwrap()["status"], "resolved");
});

store_matrix!(
    filters_and_keyword_search,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let s = &env.store;
        let (store_paths, ui_paths) = (
            strings(&["src/store/tasks.rs"]),
            strings(&["src/ui/board.rs"]),
        );
        let (ci, flaky) = (strings(&["ci"]), strings(&["flaky", "ci"]));
        let a = s
            .post_finding(&NewProjectFinding {
                body: "Large futures overflow the debug stack",
                tags: &ci,
                task: Some(env.task),
                ..note(
                    &env,
                    FindingKind::Fact,
                    "Box::pin in tests, été",
                    &store_paths,
                    None,
                    0,
                )
            })
            .await
            .unwrap()
            .finding;
        let b = s
            .post_finding(&NewProjectFinding {
                body: "ETXTBSY when a script was just written",
                tags: &flaky,
                ..note(&env, FindingKind::Failed, "fake bins", &ui_paths, None, 1)
            })
            .await
            .unwrap()
            .finding;
        let ids = |v: Vec<axle::store::Finding>| v.into_iter().map(|f| f.id).collect::<Vec<_>>();
        // Newest first; a pinned note before every unpinned one.
        assert_eq!(
            ids(s.list_findings(&env.filter()).await.unwrap()),
            vec![b.id, a.id]
        );
        s.set_finding_status(&FindingStatusChange {
            id: a.id,
            action: FindingAction::Pin,
            reason: None,
            agent: None,
            now: T0,
        })
        .await
        .unwrap();
        assert_eq!(
            ids(s.list_findings(&env.filter()).await.unwrap()),
            vec![a.id, b.id]
        );
        let by = |f| list_ids(&*env.store, f);
        assert_eq!(
            by(FindingFilter {
                query: Some("STACK debug"),
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        // Case folds beyond ASCII on both backends.
        assert_eq!(
            by(FindingFilter {
                query: Some("ÉTÉ"),
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        assert_eq!(
            by(FindingFilter {
                query: Some("box::pin"),
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        assert_eq!(
            by(FindingFilter {
                query: Some("stack etxtbsy"),
                ..env.filter()
            })
            .await,
            vec![]
        );
        assert_eq!(
            by(FindingFilter {
                query: Some("  "),
                ..env.filter()
            })
            .await
            .len(),
            2
        );
        let flaky_only = strings(&["flaky"]);
        assert_eq!(
            by(FindingFilter {
                tags: &flaky_only,
                ..env.filter()
            })
            .await,
            vec![b.id]
        );
        assert_eq!(
            by(FindingFilter {
                tags: &ci,
                ..env.filter()
            })
            .await
            .len(),
            2
        );
        let dir = strings(&["./src/store/"]);
        assert_eq!(
            by(FindingFilter {
                paths: &dir,
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        assert_eq!(
            by(FindingFilter {
                kind: Some(FindingKind::Failed),
                ..env.filter()
            })
            .await,
            vec![b.id]
        );
        assert_eq!(
            by(FindingFilter {
                task: Some(env.task),
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        assert_eq!(
            by(FindingFilter {
                limit: 1,
                ..env.filter()
            })
            .await,
            vec![a.id]
        );
        let other = by(FindingFilter {
            project: ProjectId::new(),
            ..env.filter()
        })
        .await;
        assert!(other.is_empty());
    }
);

store_matrix!(embeddings_are_kept_until_the_text_changes, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let s = &env.store;
    let paths = strings(&["src/a.rs"]);
    let f = s
        .post_finding(&note(&env, FindingKind::Fact, "a", &paths, Some("x"), 0))
        .await
        .unwrap()
        .finding;
    assert_eq!(f.embedding, None);
    let need = s.list_findings_needing_embedding("m1", 10).await.unwrap();
    assert_eq!(need.iter().map(|f| f.id).collect::<Vec<_>>(), vec![f.id]);
    let v = [0.25f32, -1.0, 2.5];
    let write = FindingEmbeddingWrite {
        id: f.id,
        model: "m1",
        vector: &v,
        title: &f.title,
        body: &f.body,
    };
    assert!(s.set_finding_embedding(&write).await.unwrap());
    let got = s
        .get_finding(f.id)
        .await
        .unwrap()
        .unwrap()
        .0
        .embedding
        .unwrap();
    assert_eq!((got.model.as_str(), got.vector.as_slice()), ("m1", &v[..]));
    assert!(
        s.list_findings_needing_embedding("m1", 10)
            .await
            .unwrap()
            .is_empty()
    );
    // Another model wants its own vector.
    assert_eq!(
        s.list_findings_needing_embedding("m2", 10)
            .await
            .unwrap()
            .len(),
        1
    );
    // A fold clears the vector, and a vector of the old text no longer lands, even when
    // the fold carries the same timestamp.
    let folded = s
        .post_finding(&note(
            &env,
            FindingKind::Fact,
            "a, again",
            &paths,
            Some("x"),
            0,
        ))
        .await
        .unwrap()
        .finding;
    assert_eq!(folded.embedding, None);
    assert!(!s.set_finding_embedding(&write).await.unwrap());
    assert_eq!(
        s.list_findings_needing_embedding("m1", 10)
            .await
            .unwrap()
            .len(),
        1
    );
    // Archived notes need none.
    s.set_finding_status(&FindingStatusChange {
        id: f.id,
        action: FindingAction::Archive,
        reason: None,
        agent: None,
        now: T0,
    })
    .await
    .unwrap();
    assert!(
        s.list_findings_needing_embedding("m1", 10)
            .await
            .unwrap()
            .is_empty()
    );
});

store_matrix!(
    a_moved_project_s_notes_fold_and_list_under_the_target,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let clock = TestClock::new(T0);
        let local = resolve(
            &env.store,
            &clock,
            "local/mac/notes",
            Some("0123456789abcdef"),
        )
        .await;
        let local_project = local.project.as_ref().unwrap().id;
        let paths = strings(&["src/a.rs"]);
        let old = env
            .store
            .post_finding(&NewProjectFinding {
                project: local_project,
                author: Some(local.agent.id),
                ..note(
                    &env,
                    FindingKind::Fact,
                    "before the move",
                    &paths,
                    Some("x"),
                    0,
                )
            })
            .await
            .unwrap()
            .finding;
        let paths2 = strings(&["src/b.rs"]);
        let twin_paths = strings(&["src/b.rs"]);
        let local_b = env
            .store
            .post_finding(&NewProjectFinding {
                project: local_project,
                ..note(&env, FindingKind::Fact, "b, local", &paths2, Some("y"), 0)
            })
            .await
            .unwrap()
            .finding;
        let target_b = env
            .store
            .post_finding(&note(
                &env,
                FindingKind::Fact,
                "b, target",
                &twin_paths,
                Some("y"),
                1,
            ))
            .await
            .unwrap()
            .finding;
        env.store
            .move_project(local_project, env.project, T0)
            .await
            .unwrap();
        // Listed under the target, also through the retired id, and a post there folds into
        // the moved note rather than adding a twin.
        let listed = list_ids(&*env.store, env.filter()).await;
        assert_eq!(listed, vec![target_b.id, local_b.id, old.id]);
        let via_retired = list_ids(
            &*env.store,
            FindingFilter {
                project: local_project,
                ..env.filter()
            },
        )
        .await;
        assert_eq!(via_retired, listed);
        // Twins the move left open: the next post folds into the newest and supersedes the
        // other.
        let b = env
            .store
            .post_finding(&note(
                &env,
                FindingKind::Fact,
                "b, again",
                &paths2,
                Some("y"),
                2,
            ))
            .await
            .unwrap();
        assert!(b.folded);
        assert_eq!(b.finding.id, target_b.id);
        assert_eq!(b.superseded, vec![local_b.id]);
        let again = env
            .store
            .post_finding(&note(
                &env,
                FindingKind::Fact,
                "after the move",
                &paths,
                Some("x"),
                1,
            ))
            .await
            .unwrap();
        assert!(again.folded);
        assert_eq!(again.finding.id, old.id);
        // A post on the retired id lands on the target too.
        let via_old = env
            .store
            .post_finding(&NewProjectFinding {
                project: local_project,
                ..note(
                    &env,
                    FindingKind::Fact,
                    "via the old id",
                    &paths,
                    Some("x"),
                    3,
                )
            })
            .await
            .unwrap();
        assert_eq!(via_old.finding.id, old.id);
        assert_eq!(
            list_ids(&*env.store, env.filter()).await,
            vec![old.id, target_b.id]
        );
    }
);

store_matrix!(a_doc_folds_by_name_and_counts_versions, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let name = strings(&["./.planning/ROADMAP.md"]);
    let tags = strings(&["gsd"]);
    let doc = |body: &'static str, minutes| NewProjectFinding {
        body,
        tags: &tags,
        ..note(&env, FindingKind::Doc, "Roadmap", &name, None, minutes)
    };
    let v1 = env.store.post_finding(&doc("phase 1", 0)).await.unwrap();
    let f = &v1.finding;
    assert_eq!(f.fold_key.as_deref(), Some(".planning/ROADMAP.md"));
    assert_eq!((f.version, f.bytes, v1.unchanged), (1, 7, false));
    // A note on the same path never folds with it: the kind is part of the key.
    let other = env
        .store
        .post_finding(&note(
            &env,
            FindingKind::Fact,
            "a fact",
            &name,
            Some("x"),
            1,
        ))
        .await
        .unwrap();
    assert_ne!(other.finding.id, f.id);

    // The same title, body and tags: nothing written, not even an event.
    let same = env.store.post_finding(&doc("phase 1", 2)).await.unwrap();
    assert!(same.unchanged && !same.folded);
    assert_eq!((same.finding.id, same.finding.version), (f.id, 1));
    assert_eq!(same.finding.updated_at, T0);
    let (_, events) = env.store.get_finding(f.id).await.unwrap().unwrap();
    assert_eq!(events.len(), 1);

    let v2 = env
        .store
        .post_finding(&doc("phase 1 and 2", 3))
        .await
        .unwrap();
    assert!(v2.folded && !v2.unchanged);
    assert_eq!((v2.finding.id, v2.finding.version), (f.id, 2));
    let (_, events) = env.store.get_finding(f.id).await.unwrap().unwrap();
    assert_eq!(events[1].event, FindingEventKind::Folded);
    assert_eq!(events[1].previous.as_ref().unwrap()["body"], "phase 1");
});

store_matrix!(
    a_list_reads_no_doc_body_and_leaves_docs_out_when_asked,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let name = strings(&["ROADMAP.md"]);
        let doc = env
            .store
            .post_finding(&NewProjectFinding {
                body: "the whole roadmap text",
                ..note(&env, FindingKind::Doc, "Roadmap", &name, None, 0)
            })
            .await
            .unwrap()
            .finding;
        let fact = env
            .store
            .post_finding(&NewProjectFinding {
                body: "a note body",
                ..note(&env, FindingKind::Fact, "fact", &[], None, 1)
            })
            .await
            .unwrap()
            .finding;
        let listed = env.store.list_findings(&env.filter()).await.unwrap();
        assert_eq!(listed.len(), 2);
        let d = listed.iter().find(|f| f.id == doc.id).unwrap();
        assert_eq!((d.body.as_str(), d.bytes, d.version), ("", 22, 1));
        let n = listed.iter().find(|f| f.id == fact.id).unwrap();
        assert_eq!(n.body, "a note body");
        // The keyword search still reads a doc's whole text.
        assert_eq!(
            list_ids(
                &*env.store,
                FindingFilter {
                    query: Some("roadmap TEXT"),
                    ..env.filter()
                }
            )
            .await,
            vec![doc.id]
        );
        assert_eq!(
            list_ids(
                &*env.store,
                FindingFilter {
                    no_docs: true,
                    ..env.filter()
                }
            )
            .await,
            vec![fact.id]
        );
        // `kind` asks for them even so.
        assert_eq!(
            list_ids(
                &*env.store,
                FindingFilter {
                    no_docs: true,
                    kind: Some(FindingKind::Doc),
                    ..env.filter()
                }
            )
            .await,
            vec![doc.id]
        );
        // A read by id has the body.
        let (whole, _) = env.store.get_finding(doc.id).await.unwrap().unwrap();
        assert_eq!(whole.body, "the whole roadmap text");
    }
);

store_matrix!(
    a_doc_is_found_by_its_exact_name,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let names: Vec<Vec<String>> = ["a.md", "a.md.part-1.md", "a.md.part-2.md"]
            .iter()
            .map(|n| strings(&[n]))
            .collect();
        let mut ids = Vec::new();
        for (i, name) in names.iter().enumerate() {
            // Each newer than the last: the prefix-sharing names come first in a list.
            let f = env
                .store
                .post_finding(&note(&env, FindingKind::Doc, "doc", name, None, i as i64))
                .await
                .unwrap()
                .finding;
            ids.push(f.id);
        }
        // The exact name is matched before the limit, so newer names sharing its prefix never
        // crowd it out.
        let exact = |key| FindingFilter {
            kind: Some(FindingKind::Doc),
            fold_key: Some(key),
            limit: 1,
            ..env.filter()
        };
        assert_eq!(list_ids(&*env.store, exact("a.md")).await, vec![ids[0]]);
        assert_eq!(
            list_ids(&*env.store, exact("a.md.part-2.md")).await,
            vec![ids[2]]
        );
        assert!(list_ids(&*env.store, exact("b.md")).await.is_empty());
    }
);

store_matrix!(forget_archives_with_a_recorded_reason, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let post = |title: &'static str| {
        let env = &env;
        async move {
            env.store
                .post_finding(&note(env, FindingKind::Fact, title, &[], None, 0))
                .await
                .unwrap()
                .finding
                .id
        }
    };
    let (a, b) = (post("a").await, post("b").await);
    let step = |id, action, reason| FindingStatusChange {
        id,
        action,
        reason,
        agent: Some(env.agent),
        now: T0 + Duration::minutes(1),
    };
    let s = &env.store;
    assert!(
        s.set_finding_status(&step(a, FindingAction::Forget, Some("wrong")))
            .await
            .unwrap()
    );
    // Already archived: neither forget nor archive applies again.
    assert!(
        !s.set_finding_status(&step(a, FindingAction::Forget, Some("again")))
            .await
            .unwrap()
    );
    assert!(
        !s.set_finding_status(&step(a, FindingAction::Archive, None))
            .await
            .unwrap()
    );
    let (f, events) = s.get_finding(a).await.unwrap().unwrap();
    assert_eq!(f.status, FindingStatus::Archived);
    let last = events.last().unwrap();
    assert_eq!(last.event, FindingEventKind::Archived);
    assert_eq!(axle::store::forgotten_reason(last), Some("wrong"));
    assert_eq!(last.agent, Some(env.agent));
    assert_eq!(last.previous.as_ref().unwrap()["status"], "open");
    // A plain archive is not a forget.
    assert!(
        s.set_finding_status(&step(b, FindingAction::Archive, Some("ignored")))
            .await
            .unwrap()
    );
    let (_, events) = s.get_finding(b).await.unwrap().unwrap();
    assert_eq!(axle::store::forgotten_reason(events.last().unwrap()), None);
});

store_matrix!(
    a_guarded_post_racing_a_forget_never_resurrects,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let paths = strings(&["src/race.rs"]);
        let since = T0 - Duration::days(14);
        for round in 0..20 {
            let symbol = format!("f{round}");
            // Titles differ per round, so only this round's note can match by title.
            let (v1, v2) = (format!("v1 of {symbol}"), format!("v2 of {symbol}"));
            let open = env
                .store
                .post_finding(&note(
                    &env,
                    FindingKind::Fact,
                    &v1,
                    &paths,
                    Some(&symbol),
                    0,
                ))
                .await
                .unwrap()
                .finding
                .id;
            let (s1, s2) = (env.store.clone(), env.store.clone());
            let forget = FindingStatusChange {
                id: open,
                action: FindingAction::Forget,
                reason: Some("wrong"),
                agent: Some(env.agent),
                now: T0 + Duration::minutes(1),
            };
            let post = NewProjectFinding {
                guard_since: Some(since),
                ..note(&env, FindingKind::Fact, &v2, &paths, Some(&symbol), 1)
            };
            let (forgot, posted) = tokio::join!(
                async move { s1.set_finding_status(&forget).await.unwrap() },
                async move { s2.post_finding(&post).await.unwrap() },
            );
            assert!(forgot, "round {round}");
            // The post either folded first (then was forgotten with the note) or was refused.
            if posted.forgotten_at.is_some() {
                assert_eq!(posted.finding.id, open);
            } else {
                assert!(posted.folded, "round {round}: inserted a new note");
            }
            let key = format!("src/race.rs#{symbol}");
            let still_open = env
                .store
                .list_findings(&FindingFilter {
                    fold_key: Some(&key),
                    ..env.filter()
                })
                .await
                .unwrap();
            assert!(still_open.is_empty(), "round {round}: {still_open:?}");
        }
        // Without a guard (the owner) the same post is allowed.
        let back = env
            .store
            .post_finding(&note(&env, FindingKind::Fact, "v3", &paths, Some("f0"), 2))
            .await
            .unwrap();
        assert!(back.forgotten_at.is_none() && !back.folded);
    }
);
