//! Automatic plan approval: the submission's job, its Stop and the guarded approval.

use crate::domain::{Message, MessageId, TaskId};
use crate::store::{
    NewQueuedEffect, PlanAutoApproval, PlanAutoApproved, QueuedEffect, StoreResult,
    TransitionRequest, Transitioned,
};

use super::SqliteStore;
use super::common::{transition_in, ts};
use super::effects::effect_of;
use super::messages::open_owner_mail_in;
use super::tasks::enqueue_source_lifecycle_in;
use super::wake_queue::defer_wake_in;

impl SqliteStore {
    pub(super) async fn effects_by_key(
        &self,
        kind: &str,
        keys: &[String],
    ) -> StoreResult<Vec<QueuedEffect>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let keys = serde_json::to_string(keys).expect("strings serialize");
        let rows = sqlx::query(
            "SELECT id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
                    lease_token,lease_until,last_error_class,created_at,updated_at
               FROM effects_queue
              WHERE scope_id = ?1 AND kind = ?2
                AND effect_key IN (SELECT value FROM json_each(?3))",
        )
        .bind(self.db.scope())
        .bind(kind)
        .bind(keys)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        rows.iter().map(effect_of).collect()
    }

    pub(super) async fn cancel_effect_by_key(
        &self,
        kind: &str,
        key: &str,
        reason: &str,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let n = sqlx::query(
            "UPDATE effects_queue SET state='cancelled',lease_token=NULL,lease_until=NULL,
                    last_error_class=?4,updated_at=?5
              WHERE scope_id = ?1 AND kind = ?2 AND effect_key = ?3
                AND state IN ('pending','leased')",
        )
        .bind(self.db.scope())
        .bind(kind)
        .bind(key)
        .bind(reason)
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(n == 1)
    }

    pub(super) async fn transition_task_with_effect(
        &self,
        req: &TransitionRequest,
        effect: &NewQueuedEffect,
    ) -> StoreResult<Option<Transitioned>> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let Some(done) = transition_in(&mut tx, in_scope, req, None).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        enqueue_source_lifecycle_in(&mut tx, in_scope, &done.task, req.now).await?;
        sqlx::query(
            "INSERT OR IGNORE INTO effects_queue
                (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,
                 updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
        )
        .bind(in_scope)
        .bind(effect.id.to_string())
        .bind(&effect.kind)
        .bind(&effect.effect_key)
        .bind(&effect.payload_ref)
        .bind(effect.max_attempts)
        .bind(ts::enc(effect.next_attempt_at))
        .bind(ts::enc(effect.created_at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(done))
    }

    pub(super) async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        open_owner_mail_in(&mut *self.db.read().await?, self.db.scope(), task).await
    }

    pub(super) async fn approve_plan_auto(
        &self,
        a: &PlanAutoApproval,
    ) -> StoreResult<PlanAutoApproved> {
        let in_scope = self.db.scope();
        let req = &a.transition;
        // One write transaction: SQLite runs no other write until it ends, so a Stop, a
        // message or a declaration either committed before these reads or waits for it.
        let mut tx = self.db.write().await?;
        let owned = sqlx::query(
            "UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,
                    last_error_class=NULL,updated_at=?4
              WHERE scope_id = ?1 AND id = ?2 AND lease_token = ?3 AND kind = 'plan_auto'
                AND state = 'leased' AND lease_until > ?4",
        )
        .bind(in_scope)
        .bind(a.effect.to_string())
        .bind(a.lease_token.to_string())
        .bind(ts::enc(req.now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        if !owned {
            tx.rollback().await?;
            return Ok(PlanAutoApproved::LeaseLost);
        }
        let declared: Vec<String> = sqlx::query_scalar(
            "SELECT r.glob FROM file_reservations r
               JOIN tasks t ON t.scope_id = ?1 AND t.id = r.task_id
              WHERE r.scope_id = ?1 AND r.task_id = ?2 AND r.source = 'declared'
                AND r.agent_id = t.owner_agent_id
              ORDER BY r.glob",
        )
        .bind(in_scope)
        .bind(req.task.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let mut mail: Vec<MessageId> = open_owner_mail_in(&mut tx, in_scope, req.task)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();
        mail.sort();
        let settings_changed: bool = sqlx::query_scalar(
            // Config files reach the settings as appended snapshots, not setting events.
            "SELECT EXISTS(SELECT 1 FROM setting_events WHERE scope_id = ?1 AND at > ?2)
                 OR EXISTS(SELECT 1 FROM config_snapshots WHERE scope_id = ?1 AND created_at > ?2)",
        )
        .bind(in_scope)
        .bind(ts::enc(a.settings_read_at))
        .fetch_one(&mut *tx)
        .await?;
        if settings_changed || declared != a.declared || mail != a.open_mail {
            tx.rollback().await?;
            return Ok(PlanAutoApproved::Changed);
        }
        let Some(done) = transition_in(&mut tx, in_scope, req, None).await? else {
            tx.rollback().await?;
            return Ok(PlanAutoApproved::Changed);
        };
        enqueue_source_lifecycle_in(&mut tx, in_scope, &done.task, req.now).await?;
        if let Some(w) = &a.wake {
            defer_wake_in(&mut tx, in_scope, w, &[]).await?;
        }
        tx.commit().await?;
        Ok(PlanAutoApproved::Approved(Box::new(done)))
    }
}
