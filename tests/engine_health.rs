//! The Engine page's health view: the mode, queue states, the repo join and the failure
//! window, read from a seeded store.

use crate::common;

use std::sync::Arc;

use axle::config::ServerConfig;
use axle::delivery::engine::status::{BudgetSource, CredentialBudget, EngineRuntime};
use axle::domain::{DeliveryStage, ProjectDelivery};
use axle::service::engine_health::{EngineMode, HealthWindow, QueueState, RepoNote, health};
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionWrite, EnginePass, NewEngineObservation,
    NewEngineWork, ObserveOutcome, PrKey, SnapshotWrite, Store, WorkEnd, WorkReason,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn config(env: &[(&str, &str)]) -> ServerConfig {
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        other => env.iter().find(|(n, _)| n == other).map(|(_, v)| v.clone()),
    })
    .unwrap()
}

fn on() -> ServerConfig {
    config(&[])
}

fn key(repo: &str, number: i64) -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: repo.into(),
        number,
    }
}

async fn project(store: &Arc<dyn Store>, repo: &str) {
    let p = store
        .upsert_project(&format!("github.com/{repo}"), repo, T0)
        .await
        .unwrap();
    let mut d = ProjectDelivery::defaults(&p, T0);
    d.stages = vec![DeliveryStage::InPr, DeliveryStage::Merged];
    d.github_enabled = true;
    store.set_project_delivery(&d, None, None).await.unwrap();
}

async fn observe(
    store: &Arc<dyn Store>,
    k: &PrKey,
    at: OffsetDateTime,
    failed: Option<&str>,
    truncated: bool,
) {
    store
        .record_engine_observation(&NewEngineObservation {
            id: Uuid::now_v7(),
            key: k,
            reason: WorkReason::Reconcile,
            attempt: 0,
            started_at: at,
            finished_at: at,
            duration_ms: 300,
            outcome: if failed.is_some() {
                ObserveOutcome::Failed
            } else {
                ObserveOutcome::Ok
            },
            error_class: failed,
            error: failed,
            prs_read: 3,
            written: 3,
            truncated,
            source: &axle::store::Source::new(axle::store::WorkOrigin::Reconcile, None),
        })
        .await
        .unwrap();
}

async fn dequeue_action(
    store: &Arc<dyn Store>,
    number: i64,
    reason: Option<&str>,
    first_seen_at: OffsetDateTime,
) {
    dequeue_action_row(
        store,
        number,
        reason,
        first_seen_at,
        "removed from merge queue",
        ActionOutcome::Pending,
    )
    .await;
}

async fn dequeue_action_row(
    store: &Arc<dyn Store>,
    number: i64,
    reason: Option<&str>,
    first_seen_at: OffsetDateTime,
    action_reason: &str,
    outcome: ActionOutcome,
) {
    let k = key("acme/web", number);
    let detail = serde_json::json!({
        "reason": reason,
        "at": first_seen_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
    });
    let idempotency_key = format!("dequeue_note:acme/web#{number}@removal-{number}");
    store
        .record_engine_action(&EngineActionWrite {
            key: &k,
            head_sha: "aaa",
            rule: "dequeue_note",
            task_id: None,
            decision: DecisionKind::Action,
            action_kind: Some("note_dequeued"),
            idempotency_key: Some(&idempotency_key),
            reason: action_reason,
            mode: ActionMode::Shadow,
            outcome,
            error_class: None,
            credential: None,
            detail: &detail,
            now: first_seen_at,
            source: None,
        })
        .await
        .unwrap();
}

async fn snapshot(store: &Arc<dyn Store>, k: &PrKey, state: &str) {
    let json = serde_json::json!({});
    store
        .upsert_pr_snapshot(&SnapshotWrite {
            key: k,
            head_sha: "aaa",
            base_sha: "bbb",
            state,
            draft: false,
            ci: "none",
            merge_state: "clean",
            patch_hash: None,
            snapshot: &json,
            credential: "env:AXL_GITHUB_TOKEN",
            taken_at: T0,
        })
        .await
        .unwrap();
}

async fn enqueue(store: &Arc<dyn Store>, k: &PrKey, not_before: OffsetDateTime) {
    store
        .enqueue_engine_work(&NewEngineWork {
            key: k,
            reason: WorkReason::Reconcile,
            not_before,
            now: T0 - Duration::hours(1),
            origin: axle::store::WorkOrigin::Reconcile,
            origin_detail: None,
        })
        .await
        .unwrap();
}

struct NoBudget;
impl BudgetSource for NoBudget {
    fn budgets(&self) -> Vec<CredentialBudget> {
        vec![]
    }
}

store_matrix!(
    health_off_with_nothing_stored,
    |store: Arc<dyn Store>| async move {
        let h = health(
            &*store,
            &config(&[]),
            false,
            &EngineRuntime::default(),
            HealthWindow::Day,
            T0,
        )
        .await;
        assert_eq!(h.mode, EngineMode::Off);
        assert!(!h.has_stored());
        assert!(h.queue.unwrap().rows.is_empty());
        assert!(h.repos.unwrap().is_empty());
        assert_eq!(h.failures.unwrap().observes, 0);
        assert!(h.runtime.is_none());
    }
);

store_matrix!(health_not_running_names_the_token, |store: Arc<
    dyn Store,
>| async move {
    let h = health(
        &*store,
        &on(),
        false,
        &EngineRuntime::default(),
        HealthWindow::Day,
        T0,
    )
    .await;
    // Without a GitHub credential the engine is off.
    assert_eq!(h.mode, EngineMode::Off);
    let h = health(
        &*store,
        &on(),
        true,
        &EngineRuntime::default(),
        HealthWindow::Day,
        T0,
    )
    .await;
    // Not in this process and no engine pass stored: no evidence either way.
    assert_eq!(h.mode, EngineMode::NoPass);
    let rt = EngineRuntime::default();
    rt.attach(T0, "github.com".into(), Arc::new(NoBudget));
    let h = health(&*store, &on(), true, &rt, HealthWindow::Day, T0).await;
    // The engine in this process counts before it stores a pass.
    assert!(
        matches!(&h.mode, EngineMode::Running(p) if p.at == T0),
        "{:?}",
        h.mode
    );
    assert_eq!(h.runtime.unwrap().started_at, T0);
    // No webhooks yet: the engine reconciles at the poll interval, at most.
    assert_eq!(h.reconcile.webhooks_healthy, Some(false));
    assert!(h.reconcile.effective <= h.reconcile.configured);
});

store_matrix!(
    health_classifies_queue_rows,
    |store: Arc<dyn Store>| async move {
        let lease = Duration::minutes(5);
        // Lease expired: claimed at T0-10m with a 5m lease.
        enqueue(&store, &key("acme/old", 0), T0 - Duration::hours(1)).await;
        let old = store
            .claim_engine_work(T0 - Duration::minutes(10), lease)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.key.repo_path, "acme/old");
        // Retrying: claimed, then finished with a retry.
        enqueue(&store, &key("acme/infra", 0), T0 - Duration::minutes(30)).await;
        let infra = store
            .claim_engine_work(T0 - Duration::minutes(9), lease)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(infra.key.repo_path, "acme/infra");
        assert!(
            store
                .finish_engine_work(
                    infra.id,
                    infra.lease_token.unwrap(),
                    WorkEnd::Retry {
                        not_before: T0 + Duration::minutes(12),
                        error_class: "missing_permission",
                        error: "the credential lacks a permission",
                    },
                    T0 - Duration::minutes(9),
                )
                .await
                .unwrap()
        );
        // Leased: claimed at T0, ahead of the expired lease (its `not_before` is earlier).
        enqueue(&store, &key("acme/web", 0), T0 - Duration::hours(2)).await;
        let web = store.claim_engine_work(T0, lease).await.unwrap().unwrap();
        assert_eq!(web.key.repo_path, "acme/web");
        // Queued: a PR item due in the future.
        enqueue(&store, &key("acme/api", 42), T0 + Duration::minutes(3)).await;

        let h = health(
            &*store,
            &on(),
            true,
            &EngineRuntime::default(),
            HealthWindow::Day,
            T0,
        )
        .await;
        let q = h.queue.as_ref().unwrap();
        let state = |t: &str| q.rows.iter().find(|r| r.target == t).unwrap().state;
        assert_eq!(state("acme/old"), QueueState::LeaseExpired);
        assert_eq!(state("acme/web"), QueueState::Leased);
        assert_eq!(state("acme/infra"), QueueState::Retrying);
        assert_eq!(state("acme/api #42"), QueueState::Queued);
        assert_eq!(
            (
                q.counts.queued,
                q.counts.leased,
                q.counts.retrying,
                q.counts.lease_expired
            ),
            (1, 1, 1, 1)
        );
        let infra = q.rows.iter().find(|r| r.target == "acme/infra").unwrap();
        assert_eq!(infra.error_class.as_deref(), Some("missing_permission"));
        assert_eq!(infra.attempts, 1);
        let api = q.rows.iter().find(|r| r.target == "acme/api #42").unwrap();
        assert_eq!(
            api.pr_url.as_deref(),
            Some("https://github.com/acme/api/pull/42")
        );
        assert!(!q.capped);
        assert!(h.has_stored());
    }
);

store_matrix!(
    health_counts_queue_removal_reasons_from_recent_actions,
    |store: Arc<dyn Store>| async move {
        dequeue_action_row(
            &store,
            7,
            Some("FAILED_CHECKS"),
            T0 - Duration::hours(25),
            "removed from merge queue",
            ActionOutcome::Done,
        )
        .await;
        dequeue_action(&store, 8, Some("FAILED_CHECKS"), T0 - Duration::hours(3)).await;
        dequeue_action(&store, 9, Some("MERGE_CONFLICT"), T0 - Duration::hours(4)).await;
        dequeue_action(&store, 10, None, T0 - Duration::hours(24)).await;
        dequeue_action(&store, 11, Some("FAILED_CHECKS"), T0 - Duration::hours(25)).await;
        let repeated_key = "dequeue_note:acme/web#7@removal-7";
        dequeue_action_row(
            &store,
            7,
            Some("FAILED_CHECKS"),
            T0 - Duration::hours(2),
            &format!("already done ({repeated_key})"),
            ActionOutcome::Skipped,
        )
        .await;
        // The key's earliest record is outside the window, so its later skipped retry must
        // not pull that old removal back into the 24-hour count.
        let recent_key = "dequeue_note:acme/web#12@removal-12";
        dequeue_action_row(
            &store,
            12,
            Some("FAILED_CHECKS"),
            T0 - Duration::hours(2),
            "removed from merge queue",
            ActionOutcome::Done,
        )
        .await;
        dequeue_action_row(
            &store,
            12,
            Some("FAILED_CHECKS"),
            T0 - Duration::hours(1),
            &format!("already done ({recent_key})"),
            ActionOutcome::Skipped,
        )
        .await;
        // The grouped store query must deduplicate repeated observations and remain exact
        // even when the number of ledger rows exceeds the Engine activity table's normal page cap.
        for number in 100..600 {
            dequeue_action(
                &store,
                number,
                Some("FAILED_CHECKS"),
                T0 - Duration::hours(1),
            )
            .await;
        }

        let h = health(
            &*store,
            &on(),
            true,
            &EngineRuntime::default(),
            HealthWindow::Day,
            T0,
        )
        .await;
        let removals = h.queue_removals.unwrap();
        assert_eq!(removals.total, 504);
        assert_eq!(
            removals
                .reasons
                .iter()
                .map(|r| (r.reason.as_str(), r.count))
                .collect::<Vec<_>>(),
            [
                ("failed checks", 502),
                ("merge conflict", 1),
                ("no reason given", 1)
            ]
        );
    }
);

store_matrix!(health_joins_repos, |store: Arc<dyn Store>| async move {
    for r in ["acme/docs", "acme/web", "acme/api", "acme/infra"] {
        project(&store, r).await;
    }
    observe(
        &store,
        &key("acme/web", 0),
        T0 - Duration::minutes(3),
        None,
        false,
    )
    .await;
    snapshot(&store, &key("acme/web", 1), "open").await;
    snapshot(&store, &key("acme/web", 2), "open").await;
    snapshot(&store, &key("acme/web", 3), "merged").await;
    observe(
        &store,
        &key("acme/api", 0),
        T0 - Duration::minutes(3),
        None,
        true,
    )
    .await;
    observe(
        &store,
        &key("acme/infra", 0),
        T0,
        Some("missing_permission"),
        false,
    )
    .await;
    observe(
        &store,
        &key("acme/gone", 0),
        T0 - Duration::days(2),
        None,
        false,
    )
    .await;

    let h = health(
        &*store,
        &on(),
        true,
        &EngineRuntime::default(),
        HealthWindow::Day,
        T0,
    )
    .await;
    let repos = h.repos.unwrap();
    let paths: Vec<&str> = repos.iter().map(|r| r.repo.as_str()).collect();
    assert_eq!(
        paths,
        [
            "acme/api",
            "acme/docs",
            "acme/gone",
            "acme/infra",
            "acme/web"
        ]
    );
    let note = |p: &str| repos.iter().find(|r| r.repo == p).unwrap().note.clone();
    assert_eq!(note("acme/docs"), RepoNote::Never);
    assert_eq!(note("acme/web"), RepoNote::None);
    assert_eq!(note("acme/api"), RepoNote::Truncated);
    assert_eq!(
        note("acme/infra"),
        RepoNote::Failed("missing_permission".into())
    );
    assert_eq!(note("acme/gone"), RepoNote::NoLongerRead);
    let web = repos.iter().find(|r| r.repo == "acme/web").unwrap();
    assert_eq!((web.snapshots_open, web.snapshots_total), (2, 3));
});

store_matrix!(
    health_window_counts_failures,
    |store: Arc<dyn Store>| async move {
        let k = key("acme/web", 0);
        observe(
            &store,
            &k,
            T0 - Duration::hours(1),
            Some("budget_capped"),
            false,
        )
        .await;
        observe(
            &store,
            &k,
            T0 - Duration::hours(2),
            Some("missing_permission"),
            false,
        )
        .await;
        observe(&store, &k, T0 - Duration::minutes(5), None, false).await;
        let h = health(
            &*store,
            &on(),
            true,
            &EngineRuntime::default(),
            HealthWindow::Hour,
            T0,
        )
        .await;
        let f = h.failures.unwrap();
        assert_eq!(f.observes, 2);
        assert_eq!(f.failures, vec![("budget_capped".to_string(), 1)]);
        let h = health(
            &*store,
            &on(),
            true,
            &EngineRuntime::default(),
            HealthWindow::Day,
            T0,
        )
        .await;
        let f = h.failures.unwrap();
        assert_eq!(f.observes, 3);
        assert_eq!(f.failures.len(), 2);
        assert_eq!(f.failed(), 2);
    }
);

#[tokio::test]
async fn one_failed_read_leaves_the_other_sections() {
    // The observe log read fails; the queue and repos still read.
    let (inner, _db) = common::sqlite_store().await;
    let paused = common::pausing_store::PausingStore::new(inner.clone());
    paused.fail_once("engine_observation_tally");
    let store: Arc<dyn Store> = paused;
    enqueue(&store, &key("acme/web", 0), T0).await;
    let h = health(
        &*store,
        &on(),
        true,
        &EngineRuntime::default(),
        HealthWindow::Day,
        T0,
    )
    .await;
    assert!(h.failures.is_err());
    assert_eq!(h.queue.unwrap().rows.len(), 1);
    assert!(h.repos.is_ok());
}

fn pass(at: OffsetDateTime) -> EnginePass {
    EnginePass {
        at,
        host: "axl-worker-0".into(),
        role: "worker".into(),
    }
}

store_matrix!(
    health_reports_any_engine_from_its_last_pass,
    |store: Arc<dyn Store>| async move {
        // A web pod, or a replica that is not the leader: no engine in this process.
        let web = EngineRuntime::default();
        let config = on();
        let at = |now| health(&*store, &config, true, &web, HealthWindow::Day, now);
        assert_eq!(at(T0).await.mode, EngineMode::NoPass);
        let every = Duration::try_from(at(T0).await.reconcile.configured).unwrap();
        store.record_engine_pass(&pass(T0 - every)).await.unwrap();
        assert_eq!(
            store.last_engine_pass().await.unwrap(),
            Some(pass(T0 - every))
        );
        // The worker's fresh pass, with its host and role.
        let h = at(T0).await;
        assert_eq!(h.mode, EngineMode::Running(pass(T0 - every)));
        assert!(h.mode.running());
        // Still fresh at three intervals; stale after.
        let h = at(T0 + every * 2).await;
        assert_eq!(h.mode, EngineMode::Running(pass(T0 - every)));
        let h = at(T0 + every * 2 + Duration::seconds(1)).await;
        assert_eq!(h.mode, EngineMode::Stale(pass(T0 - every)));
        assert!(!h.mode.running());
        // A later pass replaces the earlier one, host and role too.
        let later = EnginePass {
            at: T0 + every * 3,
            host: "axl-1".into(),
            role: "all".into(),
        };
        store.record_engine_pass(&later).await.unwrap();
        assert_eq!(
            at(T0 + every * 3).await.mode,
            EngineMode::Running(later.clone())
        );
        // Without a credential here, the stored pass still answers: a web process beside a
        // worker that has one.
        let h = health(
            &*store,
            &on(),
            false,
            &web,
            HealthWindow::Day,
            T0 + every * 3,
        )
        .await;
        assert_eq!(h.mode, EngineMode::Running(later.clone()));
        // The engine in this process counts when its own start is newer than the stored pass,
        // and goes stale like any other.
        let late = T0 + every * 99;
        let rt = EngineRuntime::default();
        rt.attach(late, "github.com".into(), Arc::new(NoBudget));
        let h = health(&*store, &on(), true, &rt, HealthWindow::Day, late).await;
        assert!(
            matches!(&h.mode, EngineMode::Running(p) if p.at == late),
            "{:?}",
            h.mode
        );
        let h = health(
            &*store,
            &on(),
            true,
            &rt,
            HealthWindow::Day,
            late + every * 4,
        )
        .await;
        assert!(
            matches!(&h.mode, EngineMode::Stale(p) if p.at == late),
            "{:?}",
            h.mode
        );
    }
);
