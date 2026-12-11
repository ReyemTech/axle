//! The dependency notice ledger (`dependency_notices`): the wake outcome and the reads. The
//! rows are written by `common::issue_notice`, inside the stage move's transaction.

use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use crate::domain::TaskId;
use crate::store::{
    DependencyNotice, NOTICE_REASON_MAX, NoticeKey, NoticeKind, NoticeWoke, StoreError, StoreResult,
};

use super::SqliteStore;
use super::common::{ts, uuid_of};

macro_rules! notice_cols {
    () => {
        "dependent_id, blocker_id, stage, kind, version, url, woke, reason, created_at"
    };
}

fn notice_from(row: &SqliteRow) -> StoreResult<DependencyNotice> {
    let kind: String = row.try_get("kind")?;
    let woke: Option<String> = row.try_get("woke")?;
    let at: String = row.try_get("created_at")?;
    Ok(DependencyNotice {
        dependent: uuid_of(&row.try_get::<String, _>("dependent_id")?)?,
        blocker: uuid_of(&row.try_get::<String, _>("blocker_id")?)?,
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
        created_at: ts::dec(&at)?,
    })
}

impl SqliteStore {
    pub(super) async fn record_notice_wake(
        &self,
        key: &NoticeKey,
        woke: NoticeWoke,
        reason: &str,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let reason: String = reason.chars().take(NOTICE_REASON_MAX).collect();
        let mut tx = self.db.write().await?;
        let done = sqlx::query(
            "UPDATE dependency_notices SET woke = ?6, reason = ?7
              WHERE scope_id = ?1 AND dependent_id = ?2 AND blocker_id = ?3 AND stage = ?4
                AND kind = ?5 AND woke IS NULL",
        )
        .bind(in_scope)
        .bind(key.dependent.to_string())
        .bind(key.blocker.to_string())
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
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            notice_cols!(),
            " FROM dependency_notices
              WHERE scope_id = ?1 AND (dependent_id = ?2 OR blocker_id = ?2)
              ORDER BY created_at, blocker_id, dependent_id, kind, stage"
        ))
        .bind(in_scope)
        .bind(task.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(notice_from)
        .collect()
    }

    pub(super) async fn recent_notices(&self, limit: u32) -> StoreResult<Vec<DependencyNotice>> {
        let in_scope = self.db.scope();
        sqlx::query(concat!(
            "SELECT ",
            notice_cols!(),
            " FROM dependency_notices WHERE scope_id = ?1
              ORDER BY created_at DESC, blocker_id, dependent_id, kind, stage LIMIT ?2"
        ))
        .bind(in_scope)
        .bind(i64::from(limit))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(notice_from)
        .collect()
    }
}
