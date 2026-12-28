//! Automatic plan approval: the submission's job, its Stop and the guarded approval.

use crate::domain::{Message, MessageId, TaskId};
use crate::store::{
    NewQueuedEffect, PlanAutoApproval, PlanAutoApproved, QueuedEffect, StoreResult,
    TransitionRequest, Transitioned,
};

use super::PostgresStore;
use super::common::{begin, task_lock, transition_in};
use super::effects::effect_of;
use super::messages::open_owner_mail_in;
use super::tasks::enqueue_source_lifecycle_in;
use super::wake_queue::defer_wake_in;

impl PostgresStore {
    pub(super) async fn effects_by_key(
        &self,
        kind: &str,
        keys: &[String],
    ) -> StoreResult<Vec<QueuedEffect>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.db.read().await?;
        let rows = sqlx::query(
            "SELECT id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
                    lease_token,lease_until,last_error_class,created_at,updated_at
               FROM effects_queue
              WHERE scope_id = axl_current_scope() AND kind = $1 AND effect_key = ANY($2)",
        )
        .bind(kind)
        .bind(keys)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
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
                    last_error_class=$3,updated_at=$4
              WHERE scope_id = axl_current_scope() AND kind = $1 AND effect_key = $2
                AND state IN ('pending','leased')",
        )
        .bind(kind)
        .bind(key)
        .bind(reason)
        .bind(now)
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
        let mut tx = begin(&self.db).await?;
        let Some(done) = transition_in(&mut tx, req, None).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        enqueue_source_lifecycle_in(&mut tx, &done.task, req.now).await?;
        sqlx::query(
            "INSERT INTO effects_queue
                (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,
                 updated_at)
             VALUES (axl_current_scope(),$1,$2,$3,$4,$5,$6,$7,$7)
             ON CONFLICT (scope_id,kind,effect_key) DO NOTHING",
        )
        .bind(effect.id)
        .bind(&effect.kind)
        .bind(&effect.effect_key)
        .bind(&effect.payload_ref)
        .bind(effect.max_attempts)
        .bind(effect.next_attempt_at)
        .bind(effect.created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(done))
    }

    pub(super) async fn open_owner_mail(&self, task: TaskId) -> StoreResult<Vec<Message>> {
        let mut tx = self.db.read().await?;
        let mail = open_owner_mail_in(&mut tx, task).await?;
        tx.commit().await?;
        Ok(mail)
    }

    pub(super) async fn approve_plan_auto(
        &self,
        a: &PlanAutoApproval,
    ) -> StoreResult<PlanAutoApproved> {
        let req = &a.transition;
        let mut tx = begin(&self.db).await?;
        // The lock order (see `TASK_LOCK`): before any row lock. Then the task row, so a
        // message about the task (which share-locks it) or a declaration (which locks it)
        // either committed before the reads below or waits for this transaction.
        task_lock(&mut tx).await?;
        sqlx::query("SELECT 1 FROM tasks WHERE id = $1 FOR UPDATE")
            .bind(req.task.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
        // A Stop (or another worker's recovery) that committed first left the row without
        // this lease; one that comes later waits on this row lock and then finds it done.
        let owned = sqlx::query(
            "UPDATE effects_queue SET state='done',lease_token=NULL,lease_until=NULL,
                    last_error_class=NULL,updated_at=$3
              WHERE scope_id = axl_current_scope() AND id = $1 AND lease_token = $2
                AND kind = 'plan_auto' AND state = 'leased' AND lease_until > $3",
        )
        .bind(a.effect)
        .bind(a.lease_token)
        .bind(req.now)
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
               JOIN tasks t ON t.id = r.task_id
              WHERE r.task_id = $1 AND r.source = 'declared' AND r.agent_id = t.owner_agent_id
              ORDER BY r.glob COLLATE \"C\"",
        )
        .bind(req.task.as_uuid())
        .fetch_all(&mut *tx)
        .await?;
        let mut mail: Vec<MessageId> = open_owner_mail_in(&mut tx, req.task)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();
        mail.sort();
        // shortcut: a settings write racing this statement is not locked out; the window is
        // the few statements to commit, and the next decision reads the settings again.
        let settings_changed: bool =
            // Config files reach the settings as appended snapshots, not setting events.
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM setting_events WHERE at > $1)
                     OR EXISTS(SELECT 1 FROM config_snapshots WHERE created_at > $1)",
            )
                .bind(a.settings_read_at)
                .fetch_one(&mut *tx)
                .await?;
        if settings_changed || declared != a.declared || mail != a.open_mail {
            tx.rollback().await?;
            return Ok(PlanAutoApproved::Changed);
        }
        let Some(done) = transition_in(&mut tx, req, None).await? else {
            tx.rollback().await?;
            return Ok(PlanAutoApproved::Changed);
        };
        enqueue_source_lifecycle_in(&mut tx, &done.task, req.now).await?;
        if let Some(w) = &a.wake {
            defer_wake_in(&mut tx, w, &[]).await?;
        }
        tx.commit().await?;
        Ok(PlanAutoApproved::Approved(Box::new(done)))
    }
}
