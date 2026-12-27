use super::SqliteStore;
use super::common::ts;
use crate::store::*;
use uuid::Uuid;

/// `apply` in the open transaction; `false` when the source no longer serves `apply.expect`.
async fn apply_move(
    conn: &mut sqlx::SqliteConnection,
    db: &super::ScopedPool,
    apply: &SourceMove,
    now: &str,
) -> StoreResult<bool> {
    let moved = sqlx::query("UPDATE sources SET rev=?3,live_commit=?3,policy=COALESCE(?4,policy),updated_at=?5 WHERE scope_id=?1 AND id=?2 AND rev=?6 AND (?7 IS NULL OR (ref=?7 AND path=?8))")
        .bind(db.scope()).bind(apply.source_id.to_string()).bind(&apply.revision).bind(&apply.policy).bind(now).bind(&apply.expect)
        .bind(apply.follows.as_ref().map(|f| &f.0)).bind(apply.follows.as_ref().map(|f| &f.1))
        .execute(&mut *conn).await?;
    Ok(moved.rows_affected() == 1)
}

impl SqliteStore {
    pub(super) async fn record_source_poll(&self, x: &SourcePollWrite) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(x.now);
        // The guard first: every write below assumes the source still serves `expect_rev` under
        // `expect_policy`; the row stays locked (or the database written) until commit.
        let current = sqlx::query(
            "UPDATE sources SET seen_commit=COALESCE(?3,seen_commit),updated_at=?4 WHERE scope_id=?1 AND id=?2 AND rev=?5 AND policy=?6",
        )
        .bind(self.db.scope())
        .bind(x.source_id.to_string())
        .bind(&x.seen_commit)
        .bind(&now)
        .bind(&x.expect_rev)
        .bind(&x.expect_policy)
        .execute(&mut *tx)
        .await?;
        if current.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(apply) = &x.apply
            && !apply_move(&mut tx, &self.db, apply, &now).await?
        {
            return Ok(false);
        }
        if let Some(c) = &x.change {
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=?4 WHERE scope_id=?1 AND kind=?2 AND subject=?3 AND state='open'")
                .bind(self.db.scope()).bind(&c.kind).bind(&c.subject).bind(&now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'open',?8)")
                .bind(self.db.scope()).bind(c.id.to_string()).bind(&c.kind).bind(&c.subject).bind(c.from_value.as_ref().map(serde_json::Value::to_string)).bind(c.to_value.as_ref().map(serde_json::Value::to_string)).bind(c.snapshot_id.map(|v| v.to_string())).bind(ts::enc(c.created_at)).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn decide_source_change(
        &self,
        id: Uuid,
        state: &str,
        actor: &str,
        now: time::OffsetDateTime,
        apply: Option<&SourceMove>,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let now = ts::enc(now);
        let decided = sqlx::query("UPDATE pending_changes SET state=?2,decided_by=?3,decided_at=?4 WHERE scope_id=?1 AND id=?5 AND state='open' AND ?2 IN ('approved','rejected')")
            .bind(self.db.scope()).bind(state).bind(actor).bind(&now).bind(id.to_string()).execute(&mut *tx).await?;
        if decided.rows_affected() == 0 {
            return Err(StoreError::NotFound("pending change"));
        }
        if let Some(apply) = apply
            && !apply_move(&mut tx, &self.db, apply, &now).await?
        {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }
}
