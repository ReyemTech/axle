//! The engine's decide-and-record path: the record-only executor writes one
//! `engine_actions` row per decision and counts repeats, and the rule pass runs the rules
//! for in-flight PRs, compares them with the old poller and writes nothing else.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::delivery::engine::decide::{Action, ActionKind, Decision, RuleId};
use axle::delivery::engine::execute::{Executor, PrDecisions};
use axle::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineActionFilter, EngineActionWrite, PrKey, Store,
};
use time::OffsetDateTime;
use time::macros::datetime;

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

fn key() -> PrKey {
    PrKey {
        forge: "github".into(),
        host: "github.com".into(),
        repo_path: "acme/web".into(),
        number: 7,
    }
}

fn decisions() -> Vec<Decision> {
    vec![
        Decision::Act(Action {
            rule: RuleId::CiNote,
            kind: ActionKind::NoteCiFailing {
                failing: vec!["lint".into()],
            },
            idempotency_key: "ci_note:acme/web#7@aaa".into(),
            reason: "CI failing on head aaa: lint".into(),
        }),
        Decision::skip(RuleId::FindingsNote, "no open review feedback"),
        Decision::skip(RuleId::ReviewRound, "waiting for Codex's first round"),
    ]
}

store_matrix!(executor_records_each_decision_once, |store: Arc<
    dyn Store,
>| async move {
    let ex = Executor::shadow(store.clone());
    let k = key();
    let ds = decisions();
    let task = uuid::Uuid::now_v7();
    let d = PrDecisions {
        key: &k,
        head_sha: "aaa",
        task_id: Some(task),
        credential: Some("env:AXL_GITHUB_MERGE_TOKEN"),
        decisions: &ds,
    };
    for i in 0..3 {
        let rows = ex
            .record(&d, T0 + time::Duration::minutes(i))
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
    }
    let rows = store
        .list_engine_actions(&EngineActionFilter::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r.seen_count == 3), "{rows:?}");
    assert!(rows.iter().all(|r| r.mode == ActionMode::Shadow));
    let ci = rows.iter().find(|r| r.rule == "ci_note").unwrap();
    assert_eq!(ci.outcome, ActionOutcome::Pending);
    assert_eq!(ci.action_kind.as_deref(), Some("note_ci_failing"));
    assert_eq!(ci.detail, serde_json::json!({"failing": ["lint"]}));
    assert_eq!(ci.credential.as_deref(), Some("env:AXL_GITHUB_MERGE_TOKEN"));
    assert_eq!(ci.task_id, Some(task));
    let skip = rows.iter().find(|r| r.rule == "findings_note").unwrap();
    assert_eq!(
        (skip.decision, skip.outcome),
        (DecisionKind::Skip, ActionOutcome::Skipped)
    );

    // A changed decision is one new row.
    let mut changed = decisions();
    changed[1] = Decision::skip(
        RuleId::FindingsNote,
        "no open review feedback (2 threads resolved, outdated or the author's)",
    );
    let d = PrDecisions {
        decisions: &changed,
        ..d
    };
    ex.record(&d, T0 + time::Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(
        store
            .list_engine_actions(&EngineActionFilter::default())
            .await
            .unwrap()
            .len(),
        4
    );
});

store_matrix!(
    executor_skips_done_keys,
    |store: Arc<dyn Store>| async move {
        let k = key();
        let detail = serde_json::json!({});
        store
            .record_engine_action(&EngineActionWrite {
                key: &k,
                head_sha: "aaa",
                rule: "ci_note",
                task_id: None,
                decision: DecisionKind::Action,
                action_kind: Some("note_ci_failing"),
                idempotency_key: Some("ci_note:acme/web#7@aaa"),
                reason: "sent",
                mode: ActionMode::Live,
                outcome: ActionOutcome::Done,
                error_class: None,
                credential: None,
                detail: &detail,
                now: T0,
            })
            .await
            .unwrap();
        let ds = decisions();
        let rows = Executor::shadow(store.clone())
            .record(
                &PrDecisions {
                    key: &k,
                    head_sha: "aaa",
                    task_id: None,
                    credential: None,
                    decisions: &ds,
                },
                T0,
            )
            .await
            .unwrap();
        assert_eq!(rows[0].outcome, ActionOutcome::Skipped);
        assert_eq!(rows[0].reason, "already done (ci_note:acme/web#7@aaa)");
    }
);
