use super::PostgresStore;
use crate::store::*;
use uuid::Uuid;

/// `apply` in the open transaction; `false` when the source no longer serves `apply.expect`.
async fn apply_move(
    conn: &mut sqlx::PgConnection,
    apply: &SourceMove,
    now: time::OffsetDateTime,
) -> StoreResult<bool> {
    let moved = sqlx::query("UPDATE sources SET rev=$2,live_commit=$2,policy=COALESCE($3,policy),updated_at=$4 WHERE scope_id=axl_current_scope() AND id=$1 AND rev=$5 AND ($6::text IS NULL OR (ref=$6 AND path=$7))")
        .bind(apply.source_id).bind(&apply.revision).bind(&apply.policy).bind(now).bind(&apply.expect)
        .bind(apply.follows.as_ref().map(|f| &f.0)).bind(apply.follows.as_ref().map(|f| &f.1))
        .execute(&mut *conn).await?;
    Ok(moved.rows_affected() == 1)
}

impl PostgresStore {
    pub(super) async fn record_source_poll(&self, x: &SourcePollWrite) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        // The guard first: every write below assumes the source still serves `expect_rev` under
        // `expect_policy`; the row stays locked (or the database written) until commit.
        let current = sqlx::query("UPDATE sources SET seen_commit=COALESCE($2,seen_commit),updated_at=$3 WHERE scope_id=axl_current_scope() AND id=$1 AND rev=$4 AND policy=$5")
            .bind(x.source_id).bind(&x.seen_commit).bind(x.now).bind(&x.expect_rev).bind(&x.expect_policy).execute(&mut *tx).await?;
        if current.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(apply) = &x.apply
            && !apply_move(&mut tx, apply, x.now).await?
        {
            return Ok(false);
        }
        if let Some(c) = &x.change {
            sqlx::query("UPDATE pending_changes SET state='superseded',decided_by='axle',decided_at=$3 WHERE scope_id=axl_current_scope() AND kind=$1 AND subject=$2 AND state='open'")
                .bind(&c.kind).bind(&c.subject).bind(x.now).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO pending_changes(scope_id,id,kind,subject,from_value,to_value,snapshot_id,state,created_at) VALUES(axl_current_scope(),$1,$2,$3,$4,$5,$6,'open',$7)")
                .bind(c.id).bind(&c.kind).bind(&c.subject).bind(&c.from_value).bind(&c.to_value).bind(c.snapshot_id).bind(c.created_at).execute(&mut *tx).await?;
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
        let decided = sqlx::query("UPDATE pending_changes SET state=$1,decided_by=$2,decided_at=$3 WHERE scope_id=axl_current_scope() AND id=$4 AND state='open' AND $1 IN ('approved','rejected')")
            .bind(state).bind(actor).bind(now).bind(id).execute(&mut *tx).await?;
        if decided.rows_affected() == 0 {
            return Err(StoreError::NotFound("pending change"));
        }
        if let Some(apply) = apply
            && !apply_move(&mut tx, apply, now).await?
        {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }
}
