use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{
    Actor, Eligibility, ProjectId, SessionId, StandingJobId, TaskEvent, TaskEventKind, TaskStatus,
};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::task_sources::TaskSourceService;
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{
    ClaimRequest, Claimant, EffectClaim, EffectRenewal, EffectSettlement, ExternalRef,
    ExternalRefDraft, LeaseUpdate, NewQueuedEffect, NewTaskSourceEffect, StandingJobDraft,
    StandingJobWrite, Store, StuckEffectsQuery, TaskSourceConfig, TaskSourceEffectClaim,
    TransitionRequest,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const NOW: OffsetDateTime = datetime!(2026-12-17 9:00 UTC);

store_matrix!(effects_queue_deduplicates_stable_kind_key, |store: Arc<
    dyn Store,
>| async move {
    let item = NewQueuedEffect {
        id: uuid::Uuid::now_v7(),
        kind: "task_source.accept".into(),
        effect_key: "accept:task-1".into(),
        payload_ref: "task-source-effect:abc".into(),
        max_attempts: 8,
        next_attempt_at: NOW,
        created_at: NOW,
    };
    assert!(store.enqueue_effect(&item).await.unwrap());
    let duplicate = NewQueuedEffect {
        id: uuid::Uuid::now_v7(),
        ..item
    };
    assert!(!store.enqueue_effect(&duplicate).await.unwrap());
});

store_matrix!(
    effects_queue_fences_leases_and_dead_letters_at_limit,
    |store: Arc<dyn Store>| async move {
        let item = NewQueuedEffect {
            id: uuid::Uuid::now_v7(),
            kind: "test".into(),
            effect_key: "fenced".into(),
            payload_ref: "test:1".into(),
            max_attempts: 2,
            next_attempt_at: NOW,
            created_at: NOW,
        };
        assert!(store.enqueue_effect(&item).await.unwrap());
        let claim = |now| EffectClaim {
            now,
            lease: Duration::seconds(10),
            limit: 10,
        };
        let first = store
            .claim_effects(claim(NOW))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(first.attempts, 1);
        assert!(
            store
                .renew_effect(EffectRenewal {
                    id: first.id,
                    lease_token: first.lease_token.unwrap(),
                    now: NOW + Duration::seconds(1),
                    lease_until: NOW + Duration::seconds(15)
                })
                .await
                .unwrap()
        );
        assert!(
            !store
                .renew_effect(EffectRenewal {
                    id: first.id,
                    lease_token: uuid::Uuid::now_v7(),
                    now: NOW + Duration::seconds(1),
                    lease_until: NOW + Duration::seconds(16)
                })
                .await
                .unwrap()
        );
        let stale = EffectSettlement {
            id: first.id,
            lease_token: uuid::Uuid::now_v7(),
            now: NOW + Duration::seconds(1),
            next_attempt_at: None,
            error_class: None,
        };
        assert!(!store.settle_effect(&stale).await.unwrap());
        let held = EffectSettlement {
            id: first.id,
            lease_token: first.lease_token.unwrap(),
            now: NOW + Duration::seconds(2),
            next_attempt_at: Some(NOW + Duration::seconds(5)),
            error_class: None,
        };
        assert!(store.hold_effect(&held).await.unwrap());
        let first = store
            .claim_effects(claim(NOW + Duration::seconds(5)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            first.attempts, 1,
            "a hold must not consume the retry budget"
        );
        let retry = EffectSettlement {
            id: first.id,
            lease_token: first.lease_token.unwrap(),
            now: NOW + Duration::seconds(6),
            next_attempt_at: Some(NOW + Duration::seconds(10)),
            error_class: Some("temporary".into()),
        };
        assert!(store.settle_effect(&retry).await.unwrap());
        let second = store
            .claim_effects(claim(NOW + Duration::seconds(10)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(second.attempts, 2);
        let failed = EffectSettlement {
            id: second.id,
            lease_token: second.lease_token.unwrap(),
            now: NOW + Duration::seconds(11),
            next_attempt_at: Some(NOW + Duration::seconds(12)),
            error_class: Some("temporary".into()),
        };
        assert!(store.settle_effect(&failed).await.unwrap());
        assert!(
            store
                .claim_effects(claim(NOW + Duration::seconds(20)))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .retry_dead_effect(item.id, NOW + Duration::seconds(21))
                .await
                .unwrap()
        );
        let manual = store
            .claim_effects(claim(NOW + Duration::seconds(21)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(manual.attempts, 1);
        assert!(
            store
                .settle_effect(&EffectSettlement {
                    id: manual.id,
                    lease_token: manual.lease_token.unwrap(),
                    now: NOW + Duration::seconds(22),
                    next_attempt_at: None,
                    error_class: None,
                })
                .await
                .unwrap()
        );
        let abandoned = NewQueuedEffect {
            id: uuid::Uuid::now_v7(),
            effect_key: "expired-lease".into(),
            ..item
        };
        assert!(store.enqueue_effect(&abandoned).await.unwrap());
        let expired_owner = store
            .claim_effects(claim(NOW + Duration::seconds(22)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        let recovered = store
            .claim_effects(claim(NOW + Duration::seconds(32)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(recovered.id, expired_owner.id);
        assert_eq!(recovered.attempts, 2);
        let old_completion = EffectSettlement {
            id: expired_owner.id,
            lease_token: expired_owner.lease_token.unwrap(),
            now: NOW + Duration::seconds(33),
            next_attempt_at: None,
            error_class: None,
        };
        assert!(!store.settle_effect(&old_completion).await.unwrap());
        let max_crash = NewQueuedEffect {
            id: uuid::Uuid::now_v7(),
            kind: "test".into(),
            effect_key: "max-at-expiry".into(),
            payload_ref: "test:2".into(),
            max_attempts: 1,
            next_attempt_at: NOW + Duration::seconds(40),
            created_at: NOW,
        };
        assert!(store.enqueue_effect(&max_crash).await.unwrap());
        let _last_attempt = store
            .claim_effects(claim(NOW + Duration::seconds(40)))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert!(
            store
                .claim_effects(claim(NOW + Duration::seconds(50)))
                .await
                .unwrap()
                .is_empty()
        );
        let stuck = store
            .list_stuck_effects(StuckEffectsQuery {
                now: NOW + Duration::seconds(50),
                limit: 50,
            })
            .await
            .unwrap();
        assert!(
            stuck
                .iter()
                .any(|effect| effect.id == max_crash.id && effect.state == "dead")
        );
        assert!(
            store
                .retry_dead_effect(max_crash.id, NOW + Duration::seconds(51))
                .await
                .unwrap()
        );
    }
);

async fn linked_task(store: &Arc<dyn Store>) -> (ProjectId, axle::domain::TaskId) {
    let clock = TestClock::new(NOW);
    let identity = IdentityService::resolve(
        &**store,
        &clock,
        IdentityInput {
            project_key: Some("example/task-sources".into()),
            folder: None,
            host: "host".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap();
    let svc = TaskService::new(
        store.clone(),
        Arc::new(clock),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let task = svc
        .create(
            Caller::Agent(&identity),
            NewTask {
                project_id: identity.project.as_ref().unwrap().id,
                title: "source-backed task".into(),
                eligibility: Eligibility::default(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    (task.project_id, task.id)
}

store_matrix!(config_upsert_and_read, |store: Arc<dyn Store>| async move {
    let project = store
        .upsert_project("example/config", "Config", NOW)
        .await
        .unwrap();
    let config = TaskSourceConfig {
        project_id: project.id,
        source: "github".into(),
        host: "github.com".into(),
        external_project_id: "repo:123".into(),
        enabled: true,
        trigger: "label:axle".into(),
        config_json: r#"{"repo":"owner/repo"}"#.into(),
        updated_at: NOW,
        standing_job_id: None,
    };
    store.set_task_source_config(&config).await.unwrap();
    assert_eq!(
        store
            .get_task_source_config(project.id, "github", "github.com")
            .await
            .unwrap(),
        Some(config.clone())
    );
    let updated = TaskSourceConfig {
        external_project_id: "repo:456".into(),
        enabled: false,
        updated_at: NOW + Duration::minutes(1),
        standing_job_id: None,
        ..config
    };
    store.set_task_source_config(&updated).await.unwrap();
    assert_eq!(
        store
            .get_task_source_config(project.id, "github", "github.com")
            .await
            .unwrap(),
        Some(updated)
    );
});

store_matrix!(
    list_task_source_configs_is_scoped_and_filters_source_host,
    |store: Arc<dyn Store>| async move {
        let a = store
            .upsert_project("example/source-a", "A", NOW)
            .await
            .unwrap();
        let b = store
            .upsert_project("example/source-b", "B", NOW)
            .await
            .unwrap();
        for (project_id, source, host, enabled) in [
            (a.id, "github", "github.com", true),
            (b.id, "github", "github.com", false),
            (b.id, "github", "ghe.example", true),
            (b.id, "linear", "github.com", true),
        ] {
            store
                .set_task_source_config(&TaskSourceConfig {
                    project_id,
                    source: source.into(),
                    host: host.into(),
                    external_project_id: "external-project".into(),
                    enabled,
                    trigger: "label:axle".into(),
                    config_json: r#"{"repo":"acme/web"}"#.into(),
                    updated_at: NOW,
                    standing_job_id: None,
                })
                .await
                .unwrap();
        }
        let configs = store
            .list_task_source_configs("github", "github.com")
            .await
            .unwrap();
        assert_eq!(configs.len(), 2);
        assert_eq!(
            configs.iter().map(|c| c.project_id).collect::<Vec<_>>(),
            vec![a.id, b.id]
        );
        assert!(configs[0].enabled);
        assert!(!configs[1].enabled);
    }
);

store_matrix!(
    all_task_source_configs_lists_every_binding_in_scope,
    |store: Arc<dyn Store>| async move {
        let a = store
            .upsert_project("example/all-source-a", "A", NOW)
            .await
            .unwrap();
        let b = store
            .upsert_project("example/all-source-b", "B", NOW)
            .await
            .unwrap();
        for (project_id, source, host) in [
            (a.id, "feed.one", "feeds.one.test"),
            (b.id, "feed.two", "feeds.two.test"),
        ] {
            store
                .set_task_source_config(&TaskSourceConfig {
                    project_id,
                    source: source.into(),
                    host: host.into(),
                    external_project_id: String::new(),
                    enabled: true,
                    trigger: "feed".into(),
                    config_json: "{}".into(),
                    updated_at: NOW,
                    standing_job_id: None,
                })
                .await
                .unwrap();
        }
        let rows = store.list_all_task_source_configs().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|c| c.project_id == a.id && c.source == "feed.one")
        );
        assert!(
            rows.iter()
                .any(|c| c.project_id == b.id && c.source == "feed.two")
        );
    }
);

store_matrix!(
    external_ref_insert_is_idempotent_and_lookup_scoped,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        let reference = ExternalRef {
            source: "github".into(),
            host: "github.com".into(),
            external_id: "issue-node-123".into(),
            task_id,
            project_id,
            canonical_url: "https://github.com/owner/repo/issues/1".into(),
            metadata_json: r#"{"number":1}"#.into(),
            created_at: NOW,
            updated_at: NOW,
        };
        assert!(store.insert_external_ref(&reference).await.unwrap());
        assert!(
            !store
                .insert_external_ref(&ExternalRef {
                    canonical_url: "https://changed.invalid".into(),
                    ..reference.clone()
                })
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .get_external_ref("github", "github.com", "issue-node-123")
                .await
                .unwrap(),
            Some(reference)
        );
        assert_eq!(
            store
                .get_external_ref("github", "github.com", "missing")
                .await
                .unwrap(),
            None
        );
    }
);

store_matrix!(
    latest_external_ref_is_the_newest_for_its_source_and_host,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        let at = |id: &str, host: &str, minutes: i64| ExternalRef {
            source: "schedule".into(),
            host: host.into(),
            external_id: id.into(),
            task_id,
            project_id,
            canonical_url: String::new(),
            metadata_json: "{}".into(),
            created_at: NOW + time::Duration::minutes(minutes),
            updated_at: NOW + time::Duration::minutes(minutes),
        };
        assert_eq!(
            store.latest_external_ref("schedule", "p/a").await.unwrap(),
            None
        );
        let newest = at("2026-12-14T09:00", "p/a", 2);
        for r in [
            at("2026-12-13T09:00", "p/a", 1),
            newest.clone(),
            at("2026-12-15T09:00", "p/b", 3),
        ] {
            assert!(store.insert_external_ref(&r).await.unwrap());
        }
        assert_eq!(
            store.latest_external_ref("schedule", "p/a").await.unwrap(),
            Some(newest)
        );
        assert_eq!(
            store.latest_external_ref("github", "p/a").await.unwrap(),
            None
        );
    }
);

store_matrix!(
    source_effects_are_idempotent_leased_retried_and_completed,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        let external_ref = ExternalRef {
            source: "github".into(),
            host: "github.com".into(),
            external_id: "effect-issue".into(),
            task_id,
            project_id,
            canonical_url: "https://github.com/owner/repo/issues/2".into(),
            metadata_json: "{}".into(),
            created_at: NOW,
            updated_at: NOW,
        };
        assert!(store.insert_external_ref(&external_ref).await.unwrap());
        let enqueue = |id, effect_key: &str, available_at| NewTaskSourceEffect {
            id,
            source: "github".into(),
            host: "github.com".into(),
            external_id: "effect-issue".into(),
            effect_key: effect_key.into(),
            kind: "comment".into(),
            payload_json: "{}".into(),
            available_at,
            created_at: NOW,
        };
        let effect_id = uuid::Uuid::now_v7();
        assert!(
            store
                .enqueue_task_source_effect(&enqueue(effect_id, "accept:task-1", NOW))
                .await
                .unwrap()
        );
        assert!(
            !store
                .enqueue_task_source_effect(&enqueue(uuid::Uuid::now_v7(), "accept:task-1", NOW))
                .await
                .unwrap()
        );
        let claim = |now| TaskSourceEffectClaim {
            now,
            lease: Duration::minutes(1),
            limit: 10,
        };
        let first = store.claim_task_source_effects(claim(NOW)).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, effect_id);
        assert_eq!(first[0].attempts, 1);
        assert!(
            store
                .claim_task_source_effects(claim(NOW + Duration::seconds(30)))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .retry_task_source_effect(
                    effect_id,
                    1,
                    first[0].lease_token,
                    NOW + Duration::seconds(40),
                    "timeout:token secret",
                    NOW + Duration::seconds(30)
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_task_source_effects(claim(NOW + Duration::seconds(39)))
                .await
                .unwrap()
                .is_empty()
        );
        let second = store
            .claim_task_source_effects(claim(NOW + Duration::seconds(40)))
            .await
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].attempts, 2);
        assert_eq!(second[0].last_error.as_deref(), Some("unreachable"));
        assert!(!second[0].last_error.as_deref().unwrap().contains("secret"));
        let health = store
            .task_source_effect_health(project_id, "github", "github.com")
            .await
            .unwrap();
        assert_eq!(health.pending, 1);
        assert_eq!(health.last_error.as_deref(), Some("unreachable"));
        assert_eq!(health.retry_at, Some(NOW + Duration::seconds(40)));
        assert!(
            store
                .complete_task_source_effect(
                    effect_id,
                    2,
                    second[0].lease_token,
                    NOW + Duration::seconds(50)
                )
                .await
                .unwrap()
        );
        assert!(
            !store
                .complete_task_source_effect(
                    effect_id,
                    1,
                    first[0].lease_token,
                    NOW + Duration::seconds(50)
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .claim_task_source_effects(claim(NOW + Duration::minutes(2)))
                .await
                .unwrap()
                .is_empty()
        );
    }
);

store_matrix!(
    expired_source_effect_lease_is_reclaimed_with_new_attempt,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        let external_ref = ExternalRef {
            source: "github".into(),
            host: "github.com".into(),
            external_id: "expired-issue".into(),
            task_id,
            project_id,
            canonical_url: "https://github.com/owner/repo/issues/3".into(),
            metadata_json: "{}".into(),
            created_at: NOW,
            updated_at: NOW,
        };
        store.insert_external_ref(&external_ref).await.unwrap();
        let id = uuid::Uuid::now_v7();
        let effect = NewTaskSourceEffect {
            id,
            source: "github".into(),
            host: "github.com".into(),
            external_id: "expired-issue".into(),
            effect_key: "start:task-2".into(),
            kind: "comment".into(),
            payload_json: "{}".into(),
            available_at: NOW,
            created_at: NOW,
        };
        store.enqueue_task_source_effect(&effect).await.unwrap();
        let claim = |now| TaskSourceEffectClaim {
            now,
            lease: Duration::seconds(20),
            limit: 1,
        };
        let first = store.claim_task_source_effects(claim(NOW)).await.unwrap();
        assert_eq!(first[0].attempts, 1);
        let reclaimed = store
            .claim_task_source_effects(claim(NOW + Duration::seconds(20)))
            .await
            .unwrap();
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].attempts, 2);
        assert!(
            !store
                .complete_task_source_effect(
                    id,
                    1,
                    first[0].lease_token,
                    NOW + Duration::seconds(21)
                )
                .await
                .unwrap()
        );
        assert!(
            store
                .complete_task_source_effect(
                    id,
                    2,
                    reclaimed[0].lease_token,
                    NOW + Duration::seconds(21)
                )
                .await
                .unwrap()
        );
    }
);

store_matrix!(
    source_effect_retry_exhaustion_dead_letters_shared_queue_row,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "exhausted-issue".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/9".into(),
                metadata_json: "{}".into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();
        let id = uuid::Uuid::now_v7();
        store
            .enqueue_task_source_effect(&NewTaskSourceEffect {
                id,
                source: "github".into(),
                host: "github.com".into(),
                external_id: "exhausted-issue".into(),
                effect_key: "comment:exhausted".into(),
                kind: "comment".into(),
                payload_json: "{}".into(),
                available_at: NOW,
                created_at: NOW,
            })
            .await
            .unwrap();

        let mut now = NOW;
        for attempt in 1..=8 {
            let claimed = store
                .claim_task_source_effects(TaskSourceEffectClaim {
                    now,
                    lease: Duration::seconds(10),
                    limit: 1,
                })
                .await
                .unwrap();
            assert_eq!(claimed.len(), 1);
            assert_eq!(claimed[0].attempts, attempt);
            assert!(
                store
                    .retry_task_source_effect(
                        id,
                        attempt,
                        claimed[0].lease_token,
                        now + Duration::seconds(1),
                        "timeout",
                        now,
                    )
                    .await
                    .unwrap()
            );
            now += Duration::seconds(1);
        }
        assert!(
            store
                .claim_task_source_effects(TaskSourceEffectClaim {
                    now: now + Duration::minutes(1),
                    lease: Duration::seconds(10),
                    limit: 1,
                })
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .task_source_effect_health(project_id, "github", "github.com")
                .await
                .unwrap()
                .pending,
            0
        );
        let dead = store
            .list_stuck_effects(StuckEffectsQuery {
                now: now + Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(dead.len(), 1);
        assert_eq!(dead[0].id, id);
        assert_eq!(dead[0].state, "dead");
        assert_eq!(dead[0].attempts, 8);
    }
);

pg_scope_matrix!(
    task_source_config_and_external_ref_are_isolated,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let project_a = a.upsert_project("example/shared", "A", NOW).await.unwrap();
        let project_b = b.upsert_project("example/shared", "B", NOW).await.unwrap();
        let config = TaskSourceConfig {
            project_id: project_b.id,
            source: "github".into(),
            host: "github.com".into(),
            external_project_id: "repo:123".into(),
            enabled: true,
            trigger: "label:axle".into(),
            config_json: "{}".into(),
            updated_at: NOW,
            standing_job_id: None,
        };
        b.set_task_source_config(&config).await.unwrap();
        assert_eq!(
            a.get_task_source_config(project_a.id, "github", "github.com")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            a.get_external_ref("github", "github.com", "foreign")
                .await
                .unwrap(),
            None
        );
    }
);

async fn source_service(store: Arc<dyn Store>) -> (TaskSourceService, ProjectId) {
    let project = store
        .upsert_project("example/import", "Import", NOW)
        .await
        .unwrap();
    store
        .set_task_source_config(&TaskSourceConfig {
            project_id: project.id,
            source: "github".into(),
            host: "github.com".into(),
            external_project_id: "repo:abc".into(),
            enabled: true,
            trigger: "label:axle".into(),
            config_json: "{}".into(),
            updated_at: NOW,
            standing_job_id: None,
        })
        .await
        .unwrap();
    let clock = Arc::new(TestClock::new(NOW));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock,
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    (TaskSourceService::new(store, tasks), project.id)
}

fn import_input(
    project: ProjectId,
    requires_plan: bool,
    external_id: &str,
) -> (NewTask, ExternalRefDraft) {
    (
        NewTask {
            project_id: project,
            title: "Imported issue".into(),
            body: "Untrusted issue body".into(),
            requires_plan: Some(requires_plan),
            ..NewTask::default()
        },
        ExternalRefDraft {
            source: "github".into(),
            host: "github.com".into(),
            external_id: external_id.into(),
            canonical_url: format!("https://github.com/owner/repo/issues/{external_id}"),
            metadata_json: "{}".into(),
            created_at: NOW,
            standing_job_id: None,
            cap: None,
        },
    )
}

store_matrix!(source_import_dedupes_concurrent_intake, |store: Arc<
    dyn Store,
>| async move {
    let (sources, project) = source_service(store.clone()).await;
    let (a_task, a_ref) = import_input(project, true, "concurrent-issue");
    let (b_task, b_ref) = import_input(project, true, "concurrent-issue");
    let (a, b) = tokio::join!(sources.import(a_task, a_ref), sources.import(b_task, b_ref));
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.id, b.id);
    assert!(a.requires_plan);
});

store_matrix!(source_import_respects_plan_gate_setting, |store: Arc<
    dyn Store,
>| async move {
    let (sources, project) = source_service(store.clone()).await;
    let (task_with_plan, ref_with_plan) = import_input(project, true, "plan-required");
    let with_plan = sources.import(task_with_plan, ref_with_plan).await.unwrap();
    assert!(with_plan.requires_plan);
    let accepted = store
        .claim_task_source_effects(TaskSourceEffectClaim {
            now: NOW,
            lease: Duration::minutes(1),
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].kind, "comment_accepted");
    assert!(accepted[0].effect_key.ends_with(":accepted"));
    let (task_without_plan, ref_without_plan) = import_input(project, false, "no-plan");
    let without_plan = sources
        .import(task_without_plan, ref_without_plan)
        .await
        .unwrap();
    assert!(!without_plan.requires_plan);
});

store_matrix!(
    claiming_source_task_enqueues_start_effect_atomically,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "claim-issue".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/6".into(),
                metadata_json: r#"{"repository":"owner/repo","number":6}"#.into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();

        let now = NOW + Duration::minutes(1);
        let clock = TestClock::new(now);
        let identity = IdentityService::resolve(
            store.as_ref(),
            &clock,
            IdentityInput {
                project_key: Some("example/task-sources".into()),
                folder: None,
                host: "host".into(),
                harness: "codex".into(),
                session: SessionId::new(),
                token: common::token(store.as_ref()).await,
            },
        )
        .await
        .unwrap();
        let request = ClaimRequest {
            claimant: Claimant {
                agent: identity.agent.id,
                session: identity.session.id,
                token: identity.session.token_id,
                project: Some(project_id),
                harness: "codex".into(),
                host: "host".into(),
            },
            now,
            live_since: now - Duration::minutes(2),
            default_ttl: Duration::minutes(15),
            event_id: uuid::Uuid::now_v7(),
        };
        let claimed = store.claim_task(task_id, &request).await.unwrap().claimed;
        assert_eq!(claimed.unwrap().status, TaskStatus::Claimed);

        let effects = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, "comment_started");
        assert!(
            effects[0]
                .effect_key
                .starts_with(&format!("task:{task_id}:started:github.com:"))
        );
    }
);

store_matrix!(
    marking_source_task_delivered_enqueues_completion_effect_atomically,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "delivered-issue".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/7".into(),
                metadata_json: r#"{"repository":"owner/repo","number":7}"#.into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();
        let transition = TransitionRequest {
            end_live_run: false,
            task: task_id,
            from: vec![TaskStatus::Open],
            to: Some(TaskStatus::Delivering),
            owner: None,
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            now: NOW,
            token: None,
            event: TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id,
                at: NOW,
                actor: Actor::Human,
                kind: TaskEventKind::Released,
                note: None,
                payload: None,
            },
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: None,
            sanctioned: None,
            plan_only: None,
        };
        store.transition_task(&transition).await.unwrap().unwrap();
        store
            .mark_delivered(task_id, Actor::Human, None, NOW, None)
            .await
            .unwrap()
            .unwrap();

        let effects = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, "comment_completed_close");
        assert!(
            effects[0]
                .effect_key
                .starts_with(&format!("task:{task_id}:completed:github.com:"))
        );
    }
);

store_matrix!(
    task_transitions_enqueue_source_effects_atomically,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "transition-issue".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/5".into(),
                metadata_json: r#"{"repository":"owner/repo","number":5}"#.into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "transition-issue-2".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/8".into(),
                metadata_json: r#"{"repository":"owner/repo","number":8}"#.into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();
        let transition = |from, to, kind| TransitionRequest {
            end_live_run: false,
            task: task_id,
            from: vec![from],
            to: Some(to),
            owner: None,
            lease: LeaseUpdate::Keep,
            clear_owner: false,
            now: NOW,
            token: None,
            event: TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id,
                at: NOW,
                actor: Actor::Human,
                kind,
                note: None,
                payload: None,
            },
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: None,
            sanctioned: None,
            plan_only: None,
        };
        let started = store
            .transition_task(&transition(
                TaskStatus::Open,
                TaskStatus::Claimed,
                TaskEventKind::Claimed,
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(started.task.status, TaskStatus::Claimed);
        let effects = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(effects.len(), 2);
        assert!(
            effects
                .iter()
                .all(|effect| effect.kind == "comment_started")
        );
        assert!(effects.iter().all(|effect| {
            effect
                .effect_key
                .starts_with(&format!("task:{task_id}:started:github.com:"))
        }));
        assert_ne!(effects[0].effect_key, effects[1].effect_key);
        for effect in effects {
            store
                .complete_task_source_effect(effect.id, effect.attempts, effect.lease_token, NOW)
                .await
                .unwrap();
        }
        store
            .transition_task(&transition(
                TaskStatus::Claimed,
                TaskStatus::Done,
                TaskEventKind::Done,
            ))
            .await
            .unwrap()
            .unwrap();
        let final_effect = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(final_effect.len(), 2);
        assert!(
            final_effect
                .iter()
                .all(|effect| effect.kind == "comment_completed_close")
        );
        assert!(final_effect.iter().all(|effect| {
            effect
                .effect_key
                .starts_with(&format!("task:{task_id}:completed:github.com:"))
        }));
        assert_ne!(final_effect[0].effect_key, final_effect[1].effect_key);
    }
);

store_matrix!(
    linking_source_task_enqueues_non_closing_pr_reference_effect,
    |store: Arc<dyn Store>| async move {
        let (project_id, task_id) = linked_task(&store).await;
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "pr-linked-issue".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/6".into(),
                metadata_json: r#"{"repository":"owner/repo","number":6}"#.into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap();
        store
            .link_pr(&axle::store::LinkPrRequest {
                task: task_id,
                pr: axle::store::NewTaskPr {
                    repo: "owner/repo".into(),
                    number: Some(17),
                    url: "https://github.com/owner/repo/pull/17".into(),
                    linked_by: axle::domain::PrLinkedBy::Human,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: NOW,
            })
            .await
            .unwrap();
        let effects = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, "update_pr_related");
        let payload: serde_json::Value = serde_json::from_str(&effects[0].payload_json).unwrap();
        assert_eq!(payload["pr_number"], 17);
        assert_eq!(payload["issue_number"], 6);
    }
);

/// Binds the import source of `project` to `job` (as `source_service` set it up).
async fn bind_job(store: &Arc<dyn Store>, project: ProjectId, job: Option<StandingJobId>) {
    let mut config = store
        .get_task_source_config(project, "github", "github.com")
        .await
        .unwrap()
        .unwrap();
    config.standing_job_id = job;
    store.set_task_source_config(&config).await.unwrap();
    let read = store
        .get_task_source_config(project, "github", "github.com")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.standing_job_id, job);
}

store_matrix_raw!(
    source_import_routes_to_the_bound_standing_job,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let (sources, project) = source_service(store.clone()).await;
        let StandingJobWrite::Saved(job) = store
            .create_standing_job(&StandingJobDraft {
                id: StandingJobId::new(),
                project,
                name: "Issue intake",
                instructions: "Reproduce first, then fix.",
                pin_host: Some("mini"),
                pin_harness: Some("codex"),
                sources: None,
                close_issue_on_cancel: false,
                now: NOW,
            })
            .await
            .unwrap()
        else {
            panic!("job not saved");
        };
        bind_job(&store, project, Some(job.id)).await;
        let job_of = |raw: common::RawDb, task: axle::domain::TaskId| async move {
            raw.text(&format!(
                "SELECT COALESCE(CAST(standing_job_id AS TEXT), '-') FROM tasks WHERE id = '{task}'"
            ))
            .await
        };

        let (new, source_ref) = import_input(project, false, "routed");
        let routed = sources.import(new, source_ref).await.unwrap();
        assert_eq!(
            routed.eligibility,
            Eligibility {
                host: Some("mini".into()),
                harness: Some("codex".into()),
            }
        );
        // The instructions follow the untrusted source content, outside its brackets.
        let end = routed
            .body
            .find("--- end untrusted issue body ---")
            .unwrap();
        let at = routed.body.find("Reproduce first, then fix.").unwrap();
        assert!(at > end, "{}", routed.body);
        assert!(routed.body.contains("Standing job \"Issue intake\""));
        assert_eq!(job_of(raw.clone(), routed.id).await, job.id.to_string());

        // A disabled job routes nothing: default eligibility, no instructions, no job.
        assert!(
            store
                .set_standing_job_enabled(job.id, false, NOW)
                .await
                .unwrap()
        );
        let (new, source_ref) = import_input(project, false, "unrouted");
        let plain = sources.import(new, source_ref).await.unwrap();
        assert_eq!(plain.eligibility, Eligibility::default());
        assert!(!plain.body.contains("Reproduce first"));
        assert_eq!(job_of(raw.clone(), plain.id).await, "-");

        // An adapter cannot name a job itself: only the binding's enabled job counts.
        bind_job(&store, project, None).await;
        let (new, mut source_ref) = import_input(project, false, "forged");
        source_ref.standing_job_id = Some(job.id);
        let forged = sources.import(new, source_ref).await.unwrap();
        assert_eq!(job_of(raw, forged.id).await, "-");
    }
);

store_matrix!(
    cancelling_a_job_task_enqueues_issue_close_when_enabled,
    |store: Arc<dyn Store>| async move {
        let (sources, project) = source_service(store.clone()).await;
        let StandingJobWrite::Saved(job) = store
            .create_standing_job(&StandingJobDraft {
                id: StandingJobId::new(),
                project,
                name: "Issue intake",
                instructions: "Triage each new issue.",
                pin_host: None,
                pin_harness: None,
                sources: None,
                close_issue_on_cancel: true,
                now: NOW,
            })
            .await
            .unwrap()
        else {
            panic!("job not saved");
        };
        bind_job(&store, project, Some(job.id)).await;
        let (new, source_ref) = import_input(project, false, "cancelled");
        let task = sources.import(new, source_ref).await.unwrap();
        let accepted = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].kind, "comment_accepted");
        assert!(
            store
                .complete_task_source_effect(
                    accepted[0].id,
                    accepted[0].attempts,
                    accepted[0].lease_token,
                    NOW
                )
                .await
                .unwrap()
        );
        let transition = TransitionRequest {
            end_live_run: false,
            task: task.id,
            from: vec![TaskStatus::Open],
            to: Some(TaskStatus::Cancelled),
            owner: None,
            lease: LeaseUpdate::Keep,
            clear_owner: true,
            now: NOW,
            token: None,
            event: TaskEvent {
                id: uuid::Uuid::now_v7(),
                task_id: task.id,
                at: NOW,
                actor: Actor::Human,
                kind: TaskEventKind::Cancelled,
                note: Some("not a supported request".into()),
                payload: None,
            },
            plan_from: None,
            plan_to: None,
            message: None,
            latest_plan: None,
            archive_plans: false,
            block: None,
            unblock: None,
            lease_epoch: None,
            version: None,
            sanctioned: None,
            plan_only: None,
        };
        store.transition_task(&transition).await.unwrap().unwrap();

        let effects = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].kind, "comment_cancelled_close");
        let payload: serde_json::Value = serde_json::from_str(&effects[0].payload_json).unwrap();
        assert_eq!(payload["reason"], "not a supported request");
    }
);

store_matrix!(
    racing_trigger_refs_create_one_task_and_count_by_project_and_hour,
    |store: Arc<dyn Store>| async move {
        let project = store
            .upsert_project("example/trigger", "Trigger", NOW)
            .await
            .unwrap();
        let tasks = Arc::new(TaskService::new(
            store.clone(),
            Arc::new(TestClock::new(NOW)),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        let draft = |at: OffsetDateTime| ExternalRefDraft {
            source: "trigger".into(),
            host: format!("{}/bugs/00112233aabbccdd", project.id),
            external_id: "0".into(),
            canonical_url: String::new(),
            metadata_json: "{}".into(),
            created_at: at,
            standing_job_id: None,
            cap: None,
        };
        let new = |title: &str| NewTask {
            project_id: project.id,
            title: title.into(),
            requires_plan: Some(true),
            ..NewTask::default()
        };
        // Two events for the same key race to open its first task: one writes it, the
        // other gets that task back.
        let (a, b) = tokio::join!(
            tasks.create_from_source_checked(new("a"), draft(NOW)),
            tasks.create_from_source_checked(new("b"), draft(NOW)),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.0.id, b.0.id);
        assert_eq!([a.1, b.1].iter().filter(|c| **c).count(), 1);
        let hour_ago = NOW - Duration::hours(1);
        assert_eq!(
            store
                .count_external_refs_since("trigger", project.id, hour_ago)
                .await
                .unwrap(),
            1
        );
        // An older ref, another source or another project is not counted.
        let mut old = draft(NOW - Duration::minutes(61));
        old.external_id = "1".into();
        tasks
            .create_from_source_checked(new("old"), old)
            .await
            .unwrap();
        let mut other = draft(NOW);
        other.source = "schedule".into();
        tasks
            .create_from_source_checked(new("other"), other)
            .await
            .unwrap();
        assert_eq!(
            store
                .count_external_refs_since("trigger", project.id, hour_ago)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .count_external_refs_since("trigger", ProjectId::new(), hour_ago)
                .await
                .unwrap(),
            0
        );
    }
);

store_matrix!(
    a_capped_ref_lets_only_one_concurrent_insert_past_the_cap,
    |store: Arc<dyn Store>| async move {
        let project = store
            .upsert_project("example/capped", "Capped", NOW)
            .await
            .unwrap();
        let tasks = Arc::new(TaskService::new(
            store.clone(),
            Arc::new(TestClock::new(NOW)),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        ));
        let draft = |key: &str| ExternalRefDraft {
            source: "trigger".into(),
            host: format!("{}/bugs/{key}", project.id),
            external_id: "0".into(),
            canonical_url: String::new(),
            metadata_json: "{}".into(),
            created_at: NOW,
            standing_job_id: None,
            cap: Some(axle::store::RefCap {
                max: 3,
                since: NOW - Duration::hours(1),
            }),
        };
        let new = || NewTask {
            project_id: project.id,
            title: "t".into(),
            ..NewTask::default()
        };
        for key in ["a", "b"] {
            tasks
                .create_from_source_checked(new(), draft(key))
                .await
                .unwrap();
        }
        let results = futures_util::future::join_all(
            ["c", "d", "e", "f"].map(|k| tasks.create_from_source_checked(new(), draft(k))),
        )
        .await;
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.iter().all(|r| matches!(
            r,
            Ok(_) | Err(axle::service::tasks::TaskError::SourceCapped)
        )));
        assert_eq!(
            store
                .count_external_refs_since("trigger", project.id, NOW - Duration::hours(1))
                .await
                .unwrap(),
            3
        );
    }
);

/// A linked task with one queued task-source effect (`effect-legacy`), for the queue-fence
/// tests below.
async fn one_queued_effect(store: &Arc<dyn Store>) -> uuid::Uuid {
    let (project_id, task_id) = linked_task(store).await;
    assert!(
        store
            .insert_external_ref(&ExternalRef {
                source: "github".into(),
                host: "github.com".into(),
                external_id: "effect-legacy".into(),
                task_id,
                project_id,
                canonical_url: "https://github.com/owner/repo/issues/9".into(),
                metadata_json: "{}".into(),
                created_at: NOW,
                updated_at: NOW,
            })
            .await
            .unwrap()
    );
    let id = uuid::Uuid::now_v7();
    assert!(
        store
            .enqueue_task_source_effect(&NewTaskSourceEffect {
                id,
                source: "github".into(),
                host: "github.com".into(),
                external_id: "effect-legacy".into(),
                effect_key: "legacy:task".into(),
                kind: "comment".into(),
                payload_json: "{}".into(),
                available_at: NOW,
                created_at: NOW,
            })
            .await
            .unwrap()
    );
    id
}

// The legacy `task_source_effects` lease columns are a mirror older pods write: a claim and
// its completion follow the effects queue whatever they hold.
store_matrix_raw!(
    task_source_legacy_columns_are_not_fences,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let id = one_queued_effect(&store).await;
        let stale = format!(
            "UPDATE task_source_effects SET attempts = 99, claimed_at = '2099-01-01T00:00:00Z', \
             lease_until = '2099-01-01T00:00:00Z', available_at = '2099-01-01T00:00:00Z' \
             WHERE id = '{id}'"
        );
        raw.execute(&stale).await;
        let claim = |now| TaskSourceEffectClaim {
            now,
            lease: Duration::minutes(1),
            limit: 10,
        };
        let claimed = store.claim_task_source_effects(claim(NOW)).await.unwrap();
        assert_eq!(
            claimed.len(),
            1,
            "the queue says due; the mirror is ignored"
        );
        let effect = &claimed[0];
        assert_eq!((effect.id, effect.attempts), (id, 1));
        assert_eq!(effect.lease_until, Some(NOW + Duration::minutes(1)));
        // The mirror now says unleased and lapsed: the queue's live lease still holds.
        raw.execute(&format!(
            "UPDATE task_source_effects SET attempts = 0, claimed_at = NULL, \
             lease_until = '2000-01-01T00:00:00Z' WHERE id = '{id}'"
        ))
        .await;
        assert!(
            store
                .claim_task_source_effects(claim(NOW + Duration::seconds(30)))
                .await
                .unwrap()
                .is_empty()
        );
        let at = NOW + Duration::seconds(30);
        assert!(
            !store
                .complete_task_source_effect(id, 1, uuid::Uuid::now_v7(), at)
                .await
                .unwrap(),
            "a stale token is refused"
        );
        assert!(
            !store
                .complete_task_source_effect(id, 2, effect.lease_token, at)
                .await
                .unwrap(),
            "another attempt is refused"
        );
        assert!(
            store
                .complete_task_source_effect(id, 1, effect.lease_token, at)
                .await
                .unwrap()
        );
        assert!(
            !store
                .complete_task_source_effect(id, 1, effect.lease_token, at)
                .await
                .unwrap(),
            "it settles once"
        );
    }
);

// Without the legacy mirror trigger (dropped by the contract step), every task-source
// effect insert still schedules its effect.
store_matrix_raw!(
    task_source_explicit_enqueue_without_trigger,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let drop = if raw.is_sqlite() {
            "DROP TRIGGER task_source_effects_queue_insert"
        } else {
            "DROP TRIGGER task_source_effects_queue_insert ON task_source_effects"
        };
        raw.execute_raw(drop).await.unwrap();
        let id = one_queued_effect(&store).await;
        assert_eq!(
            raw.count(&format!(
                "SELECT COUNT(*) FROM effects_queue WHERE id = '{id}' \
                 AND kind = 'task_source.comment' AND state = 'pending'"
            ))
            .await,
            1
        );
        let claimed = store
            .claim_task_source_effects(TaskSourceEffectClaim {
                now: NOW,
                lease: Duration::minutes(1),
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].id, id);
    }
);
