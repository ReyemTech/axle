use sqlx::Row;

use crate::store::{OperatorTaskDispatch, StoreResult};

use super::SqliteStore;
use super::common::{ts, uuid_of};

impl SqliteStore {
    pub(super) async fn insert_operator_task_dispatch(
        &self,
        request: &OperatorTaskDispatch,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let result = sqlx::query(
            "INSERT INTO operator_task_dispatches (scope_id, token_id, request_id, task_id, payload, created_at)\n\
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (scope_id, token_id, request_id) DO NOTHING",
        )
        .bind(in_scope)
        .bind(request.token.to_string())
        .bind(request.request_id.to_string())
        .bind(request.task.to_string())
        .bind(&request.payload)
        .bind(ts::enc(request.created_at))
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
        let in_scope = self.db.scope();
        let mut conn = self.db.read().await?;
        let row = sqlx::query(
            "SELECT token_id, request_id, task_id, payload, completed, created_at\n\
             FROM operator_task_dispatches WHERE scope_id = ?1 AND token_id = ?2 AND request_id = ?3",
        )
        .bind(in_scope)
        .bind(token.to_string())
        .bind(request_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        row.map(|r| {
            Ok(OperatorTaskDispatch {
                token: uuid_of::<crate::domain::TokenId>(r.try_get("token_id")?)?,
                request_id: uuid_of(r.try_get("request_id")?)?,
                task: uuid_of::<crate::domain::TaskId>(r.try_get("task_id")?)?,
                payload: r.try_get("payload")?,
                completed: r.try_get::<i64, _>("completed")? != 0,
                created_at: ts::dec(r.try_get("created_at")?)?,
            })
        })
        .transpose()
    }

    pub(super) async fn complete_operator_task_dispatch(
        &self,
        token: crate::domain::TokenId,
        request_id: uuid::Uuid,
    ) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE operator_task_dispatches SET completed = 1\n\
             WHERE scope_id = ?1 AND token_id = ?2 AND request_id = ?3",
        )
        .bind(in_scope)
        .bind(token.to_string())
        .bind(request_id.to_string())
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let q = match payload {
            Some(_) => {
                "UPDATE operator_task_dispatches SET completed = 1, payload = ?4\n\
                 WHERE scope_id = ?1 AND token_id = ?2 AND request_id = ?3 AND completed = 0"
            }
            None => {
                "DELETE FROM operator_task_dispatches\n\
                 WHERE scope_id = ?1 AND token_id = ?2 AND request_id = ?3 AND completed = 0"
            }
        };
        let mut query = sqlx::query(q)
            .bind(in_scope)
            .bind(token.to_string())
            .bind(request_id.to_string());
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
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let result = sqlx::query(
            "UPDATE operator_task_dispatches SET created_at = ?5\n\
             WHERE scope_id = ?1 AND token_id = ?2 AND request_id = ?3 AND completed = 0\n\
               AND created_at = ?4",
        )
        .bind(in_scope)
        .bind(token.to_string())
        .bind(request_id.to_string())
        .bind(ts::enc(seen_at))
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }
}
