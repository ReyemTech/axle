//! The migrate/runtime role split.
//!
//! Row-level security is forced on every scoped table, so even the owner is subject to it,
//! but an owner can still `ALTER TABLE … NO FORCE ROW LEVEL SECURITY` or drop the policy.
//! A deployment that sets `AXL_MIGRATE_DATABASE_URL` keeps that power out of the server's
//! hands: the owner role migrates, then [`grant_runtime`] gives the `DATABASE_URL` role
//! exactly what serving needs (row access, sequences, reading `_sqlx_migrations`), and the
//! server runs as that role from then on.
//!
//! Grants are not in a migration because role names differ per deployment. They are
//! re-issued at every start (each `GRANT` is idempotent), so tables a new migration adds are
//! covered before the server serves. They run under the migration lock, on the migrator's
//! connection: two replicas granting at once fail with "tuple concurrently updated".

use sqlx::{AssertSqlSafe, Connection, PgConnection};

use crate::store::StoreResult;

/// Grants `role` what the server needs on the current schema of `migrate` (the owner's
/// connection, holding the migration lock). Nothing when `role` is the owner itself.
pub async fn grant_runtime(migrate: &mut PgConnection, role: &str) -> StoreResult<()> {
    let mut tx = migrate.begin().await?;
    let (owner, schema, grantee): (String, String, String) = sqlx::query_as(
        "SELECT current_user::text, quote_ident(current_schema()), quote_ident($1::text)",
    )
    .bind(role)
    .fetch_one(&mut *tx)
    .await?;
    if owner == role {
        return Ok(());
    }
    // `schema` and `grantee` are quoted by `quote_ident` above.
    for sql in [
        format!("GRANT USAGE ON SCHEMA {schema} TO {grantee}"),
        format!(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {grantee}"
        ),
        // Identity columns; an archive import moves them past the rows it wrote (`setval`).
        format!("GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA {schema} TO {grantee}"),
        // The runtime may read which migrations ran, never record one.
        format!("REVOKE INSERT, UPDATE, DELETE ON {schema}._sqlx_migrations FROM {grantee}"),
    ] {
        sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
