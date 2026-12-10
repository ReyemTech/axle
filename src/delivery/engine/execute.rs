//! The executor: turns decisions into `engine_actions` rows, one repo at a time. In this step
//! it runs only in record-only shadow mode: it never sends a forge write, a note or a wake.
//! An action whose idempotency key already has a `done` row is recorded as skipped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use uuid::Uuid;

use super::decide::Decision;
use crate::store::{
    ActionMode, ActionOutcome, DecisionKind, EngineAction, EngineActionWrite, PrKey, Store,
    StoreResult,
};

/// One PR's decisions at one head.
pub struct PrDecisions<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub task_id: Option<Uuid>,
    /// The key (`CredentialSource::key`) of the write credential an action would use (`None`: no write credential).
    pub credential: Option<&'a str>,
    pub decisions: &'a [Decision],
}

pub struct Executor {
    store: Arc<dyn Store>,
    /// One lock per repo, so one repo's decisions are recorded (and, later, performed) one
    /// at a time.
    repos: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Executor {
    /// The record-only executor.
    pub fn shadow(store: Arc<dyn Store>) -> Self {
        Self {
            store,
            repos: Mutex::new(HashMap::new()),
        }
    }

    fn repo_lock(&self, key: &PrKey) -> Arc<tokio::sync::Mutex<()>> {
        let name = format!("{}/{}/{}", key.forge, key.host, key.repo_path);
        self.repos
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(name)
            .or_default()
            .clone()
    }

    /// Records each decision (see the module comment); returns the rows as stored.
    pub async fn record(
        &self,
        d: &PrDecisions<'_>,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<EngineAction>> {
        let lock = self.repo_lock(d.key);
        let _held = lock.lock().await;
        let mut out = Vec::with_capacity(d.decisions.len());
        for decision in d.decisions {
            let rule = decision.rule().as_str();
            let row = match decision {
                Decision::Skip { reason, .. } => {
                    let detail = serde_json::json!({});
                    self.store
                        .record_engine_action(&EngineActionWrite {
                            key: d.key,
                            head_sha: d.head_sha,
                            rule,
                            task_id: d.task_id,
                            decision: DecisionKind::Skip,
                            action_kind: None,
                            idempotency_key: None,
                            reason,
                            mode: ActionMode::Shadow,
                            outcome: ActionOutcome::Skipped,
                            error_class: None,
                            credential: d.credential,
                            detail: &detail,
                            now,
                        })
                        .await?
                }
                Decision::Act(a) => {
                    let done = self.store.engine_action_done(&a.idempotency_key).await?;
                    let done_reason = format!("already done ({})", a.idempotency_key);
                    let detail = a.kind.detail();
                    self.store
                        .record_engine_action(&EngineActionWrite {
                            key: d.key,
                            head_sha: d.head_sha,
                            rule,
                            task_id: d.task_id,
                            decision: DecisionKind::Action,
                            action_kind: Some(a.kind.word()),
                            idempotency_key: Some(&a.idempotency_key),
                            reason: if done { &done_reason } else { &a.reason },
                            mode: ActionMode::Shadow,
                            outcome: if done {
                                ActionOutcome::Skipped
                            } else {
                                ActionOutcome::Pending
                            },
                            error_class: None,
                            credential: d.credential,
                            detail: &detail,
                            now,
                        })
                        .await?
                }
            };
            out.push(row);
        }
        Ok(out)
    }
}
