use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::store::{OperatorTaskDispatch, StoreResult};

use super::PostgresStore;
use super::common::begin;

fn dispatch_from(row: &PgRow) -> StoreResult<OperatorTaskDispatch> {
    Ok(OperatorTaskDispatch {
        token: row.try_get::<uuid::Uuid, _>("token_id")?.into(),
        request_id: row.try_get("request_id")?,
        task: row.try_get::<uuid::Uuid, _>("task_id")?.into(),
        payload: row.try_get("payload")?,
        completed: row.try_get("completed")?,
        created_at: row.try_get("created_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        let mut tx = begin(&self.db).await?;
        let result = sqlx::query(
            "INSERT INTO operator_task_dispatches (token_id, request_id, task_id, payload, created_at)\n\
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (scope_id, token_id, request_id) DO NOTHING",
        )
        .bind(request.token.as_uuid())
        .bind(request.request_id)
        .bind(request.task.as_uuid())
        .bind(&request.payload)
        .bind(request.created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn operator_task_dispatch(
        &self,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<Option<OperatorTaskDispatch>> {
        let mut tx = self.db.read().await?;
        sqlx::query(
            "SELECT token_id, request_id, task_id, payload, completed, created_at\n\
             FROM operator_task_dispatches WHERE token_id = $1 AND request_id = $2",
        )
        .bind(token.as_uuid())
        .bind(request_id)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(dispatch_from)
        .transpose()
    }

    pub(super) async fn complete_operator_task_dispatch(
        &self,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE operator_task_dispatches SET completed = true\n\
             WHERE token_id = $1 AND request_id = $2",
        )
        .bind(token.as_uuid())
        .bind(request_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn settle_operator_task_dispatch(
        &self,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
        payload: Option<&str>,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let q = match payload {
            Some(_) => {
                "UPDATE operator_task_dispatches SET completed = true, payload = $3\n\
                 WHERE token_id = $1 AND request_id = $2 AND NOT completed"
            }
            None => {
                "DELETE FROM operator_task_dispatches\n\
                 WHERE token_id = $1 AND request_id = $2 AND NOT completed"
            }
        };
        let mut query = sqlx::query(q).bind(token.as_uuid()).bind(request_id);
        if let Some(p) = payload {
            query = query.bind(p);
        }
        query.execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn take_over_operator_task_dispatch(
        &self,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
        seen_at: time::OffsetDateTime,
        now: time::OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let result = sqlx::query(
            "UPDATE operator_task_dispatches SET created_at = $4\n\
             WHERE token_id = $1 AND request_id = $2 AND NOT completed AND created_at = $3",
        )
        .bind(token.as_uuid())
        .bind(request_id)
        .bind(seen_at)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }
}
