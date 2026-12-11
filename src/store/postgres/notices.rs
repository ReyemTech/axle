//! The dependency notice ledger (`dependency_notices`): the wake outcome and the reads. The
//! rows are written by `common::issue_notice`, inside the stage move's transaction. Scope:
//! the bound scope, under row-level security.

use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::domain::TaskId;
use crate::store::{
    DependencyNotice, NOTICE_REASON_MAX, NoticeKey, NoticeKind, NoticeWoke, StoreError, StoreResult,
};

use super::PostgresStore;
use super::common::begin;

macro_rules! notice_cols {
    () => {
        "dependent_id, blocker_id, stage, kind, version, url, woke, reason, created_at"
    };
}

fn notice_from(row: &PgRow) -> StoreResult<DependencyNotice> {
    let kind: String = row.try_get("kind")?;
    let woke: Option<String> = row.try_get("woke")?;
    Ok(DependencyNotice {
        dependent: row.try_get::<Uuid, _>("dependent_id")?.into(),
        blocker: row.try_get::<Uuid, _>("blocker_id")?.into(),
        stage: row.try_get("stage")?,
        kind: NoticeKind::parse(&kind)
            .ok_or_else(|| StoreError::Corrupt(format!("notice kind {kind:?}")))?,
        version: row.try_get("version")?,
        url: row.try_get("url")?,
        woke: woke
            .map(|w| {
                NoticeWoke::parse(&w)
                    .ok_or_else(|| StoreError::Corrupt(format!("notice woke {w:?}")))
            })
            .transpose()?,
        reason: row.try_get("reason")?,
        created_at: row.try_get("created_at")?,
    })
}

impl PostgresStore {
    pub(super) async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        let reason: String = reason.chars().take(NOTICE_REASON_MAX).collect();
        let mut tx = begin(&self.db).await?;
        let done = sqlx::query(
            "UPDATE dependency_notices SET woke = $5, reason = $6
              WHERE dependent_id = $1 AND blocker_id = $2 AND stage = $3 AND kind = $4
                AND woke IS NULL",
        )
        .bind(key.dependent.as_uuid())
        .bind(key.blocker.as_uuid())
        .bind(key.stage)
        .bind(key.kind.as_str())
        .bind(woke.as_str())
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() == 1)
    }

    pub(super) async fn task_notices(&self, task: TaskId) -> StoreResult<Vec<DependencyNotice>> {
        sqlx::query(concat!(
            "SELECT ",
            notice_cols!(),
            " FROM dependency_notices
              WHERE dependent_id = $1 OR blocker_id = $1
              ORDER BY created_at, blocker_id, dependent_id, kind, stage"
        ))
        .bind(task.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(notice_from)
        .collect()
    }

    pub(super) async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        sqlx::query(concat!(
            "SELECT ",
            notice_cols!(),
            " FROM dependency_notices
              ORDER BY created_at DESC, blocker_id, dependent_id, kind, stage LIMIT $1"
        ))
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(notice_from)
        .collect()
    }
}
