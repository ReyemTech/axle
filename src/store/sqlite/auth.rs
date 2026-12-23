//! Tokens and enrollments (one-time codes and the device flow).

use std::collections::HashMap;

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::domain::{
    Enrollment, EnrollmentId, EnrollmentStatus, ScopeId, ScopeInfo, TokenId, TokenInfo, TokenKind,
};
use crate::store::{
    NewEnrollment, NewToken, OperatorToken, PollOutcome, ScopeKeyKind, StoreError, StoreResult,
    VerifiedToken, enrollment_token_label,
};

use super::SqliteStore;
use super::common::{
    drop_scope_key, insert_token_row, opt_uuid, parse_text, put_scope_key, ts, uuid_of,
};
use super::scopes::scope_from;

/// The columns `enrollment_from` reads (a macro so queries can `concat!` it statically).
macro_rules! enrollment_cols {
    () => {
        "id, kind, purpose, label, host, status, token_id, created_at, expires_at, approved_at, \
         requester_ip"
    };
}

fn token_from(row: &SqliteRow) -> StoreResult<TokenInfo> {
    let last_used: Option<&str> = row.try_get("last_used_at")?;
    let revoked: Option<&str> = row.try_get("revoked_at")?;
    Ok(TokenInfo {
        id: uuid_of(row.try_get("id")?)?,
        label: row.try_get("label")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        last_used_at: last_used.map(ts::dec).transpose()?,
        revoked_at: revoked.map(ts::dec).transpose()?,
        replaced_by: opt_uuid(row, "replaced_by")?,
    })
}

/// Reports the state of a device enrollment that could not be consumed.
fn poll_state(e: &Enrollment, now: OffsetDateTime) -> PollOutcome {
    match e.status {
        EnrollmentStatus::Consumed | EnrollmentStatus::Expired => PollOutcome::Expired,
        _ if e.expires_at <= now => PollOutcome::Expired,
        EnrollmentStatus::Denied => PollOutcome::Denied,
        EnrollmentStatus::Pending | EnrollmentStatus::Approved => PollOutcome::Pending,
    }
}

/// The guarded `from_status -> consumed` move shared by codes and device polls, inside the
/// caller's write transaction. Only when it returns a row is the token inserted and linked
/// (the label comes from that row), so a lost race creates nothing.
// The scope is one more argument than the Postgres twin, which reads it from the
// transaction.
#[allow(clippy::too_many_arguments)]
async fn consume_row(
    tx: &mut SqliteConnection,
    in_scope: &str,
    kind: &str,
    from_status: &str,
    secret_hash: &str,
    host: Option<&str>,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<Option<Enrollment>> {
    let now = ts::enc(now);
    let Some(row) = sqlx::query(concat!(
        "UPDATE enrollments SET status = 'consumed', host = COALESCE(?2, host)
         WHERE scope_id = ?1 AND secret_hash = ?3 AND kind = ?4 AND status = ?5
           AND expires_at > ?6 AND purpose = ?7
         RETURNING ",
        enrollment_cols!()
    ))
    .bind(in_scope)
    .bind(host)
    .bind(secret_hash)
    .bind(kind)
    .bind(from_status)
    .bind(&now)
    .bind(token.purpose.as_str())
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let mut e = enrollment_from(&row)?;
    insert_token_row(
        tx,
        in_scope,
        token.id,
        &enrollment_token_label(&e),
        token.hash,
        &now,
    )
    .await?;
    if e.purpose == crate::domain::EnrollmentPurpose::Node {
        super::fleet::insert_node_in(
            tx,
            in_scope,
            crate::domain::FleetNodeId::new(),
            &e.host,
            token.id,
            ts::dec(&now)?,
        )
        .await?;
    }
    if e.purpose == crate::domain::EnrollmentPurpose::Operator {
        // The role the approval chose; a paired phone (a code) is always a `device`.
        sqlx::query(
            "UPDATE tokens SET kind = 'operator',
                    role = COALESCE((SELECT role FROM enrollments
                                      WHERE scope_id = ?1 AND id = ?2), 'device')
              WHERE id = ?3",
        )
        .bind(in_scope)
        .bind(e.id.to_string())
        .bind(token.id.to_string())
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE enrollments SET token_id = ?2 WHERE scope_id = ?1 AND id = ?3")
        .bind(in_scope)
        .bind(token.id.to_string())
        .bind(e.id.to_string())
        .execute(&mut *tx)
        .await?;
    e.token_id = Some(token.id);
    Ok(Some(e))
}

fn enrollment_from(row: &SqliteRow) -> StoreResult<Enrollment> {
    let approved: Option<&str> = row.try_get("approved_at")?;
    Ok(Enrollment {
        id: uuid_of(row.try_get("id")?)?,
        kind: parse_text(row.try_get("kind")?)?,
        purpose: parse_text(row.try_get("purpose")?)?,
        label: row.try_get("label")?,
        host: row.try_get("host")?,
        status: parse_text(row.try_get("status")?)?,
        token_id: opt_uuid(row, "token_id")?,
        created_at: ts::dec(row.try_get("created_at")?)?,
        expires_at: ts::dec(row.try_get("expires_at")?)?,
        approved_at: approved.map(ts::dec).transpose()?,
        requester_ip: row.try_get("requester_ip")?,
    })
}

impl SqliteStore {
    pub(super) async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        insert_token_row(&mut tx, self.db.scope(), id, label, hash, &ts::enc(now)).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn check_token(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TokenId>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM tokens /* unscoped: server-level, checked where granted */
              WHERE hash = ?2 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?3)
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = tokens.id AND g.scope_id = ?1)
                AND EXISTS (SELECT 1 FROM scopes s /* unscoped: the scopes */
                             WHERE s.id = ?1 AND s.state = 'active')",
        )
        .bind(self.db.scope())
        .bind(hash)
        .bind(ts::enc(now))
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        id.as_deref().map(uuid_of).transpose()
    }

    pub(super) async fn stamp_token_used(
        &self,
        id: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE tokens /* unscoped: server-level, stamped where granted */
                SET last_used_at = ?2
              WHERE id = ?3 AND revoked_at IS NULL
                AND (last_used_at IS NULL OR last_used_at < ?2)
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = tokens.id AND g.scope_id = ?1)",
        )
        .bind(self.db.scope())
        .bind(ts::enc(now))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let hash: Option<String> = sqlx::query_scalar(
            "UPDATE tokens /* unscoped: server-level, revoked where granted */
                SET revoked_at = COALESCE(revoked_at, ?2) WHERE id = ?3
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = tokens.id AND g.scope_id = ?1)
             RETURNING hash",
        )
        .bind(scope)
        .bind(ts::enc(now))
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(hash) = hash else {
            return Err(StoreError::NotFound("token"));
        };
        // A revoked token resolves to no scope; its grants stay, so it is still listed.
        drop_scope_key(&mut tx, ScopeKeyKind::Token, &hash).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        sqlx::query(
            "SELECT id, label, created_at, last_used_at, revoked_at, replaced_by FROM tokens t
              WHERE t.kind = 'agent' AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = t.id AND g.scope_id = ?1)
             ORDER BY created_at, id",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(token_from)
        .collect()
    }

    pub(super) async fn list_operator_tokens(&self) -> StoreResult<Vec<OperatorToken>> {
        sqlx::query(
            "SELECT id, label, created_at, last_used_at, revoked_at, replaced_by, role
               FROM tokens t
              WHERE t.kind = 'operator' AND t.revoked_at IS NULL
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = t.id AND g.scope_id = ?1)
             ORDER BY created_at, id",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(|row| {
            let role: Option<&str> = row.try_get("role")?;
            Ok(OperatorToken {
                info: token_from(row)?,
                role: role.map(parse_text).transpose()?,
            })
        })
        .collect()
    }

    pub(super) async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        let in_scope = self.db.scope();
        let now = ts::enc(e.now);
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE enrollments SET status = 'expired'
             WHERE scope_id = ?1 AND status IN ('pending', 'approved') AND expires_at <= ?2",
        )
        .bind(in_scope)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        let cutoff = ts::enc(e.now - TimeDuration::days(1));
        sqlx::query(
            "DELETE FROM scope_keys /* unscoped: pre-scope lookup */
              WHERE (kind = 'enroll_secret' AND hash IN
                        (SELECT secret_hash FROM enrollments WHERE expires_at < ?1))
                 OR (kind = 'enroll_user_code' AND hash IN
                        (SELECT user_code_hash FROM enrollments
                          WHERE expires_at < ?1 AND user_code_hash IS NOT NULL))",
        )
        .bind(&cutoff)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM enrollments WHERE scope_id = ?1 AND expires_at < ?2")
            .bind(in_scope)
            .bind(&cutoff)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO enrollments (scope_id, id, kind, secret_hash, user_code_hash, label,
                                      host, status,
                                      created_at, expires_at, requester_ip, purpose)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?9, ?10, ?11)",
        )
        .bind(in_scope)
        .bind(e.id.to_string())
        .bind(e.kind.as_str())
        .bind(e.secret_hash)
        .bind(e.user_code_hash)
        .bind(e.label)
        .bind(e.host)
        .bind(&now)
        .bind(ts::enc(e.expires_at))
        .bind(e.requester_ip)
        .bind(e.purpose.as_str())
        .execute(&mut *tx)
        .await?;
        put_scope_key(&mut tx, in_scope, ScopeKeyKind::EnrollSecret, e.secret_hash).await?;
        if let Some(user_code) = e.user_code_hash {
            put_scope_key(&mut tx, in_scope, ScopeKeyKind::EnrollUserCode, user_code).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn consume_code(
        &self,
        secret_hash: &str,
        host: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<Option<Enrollment>> {
        let mut tx = self.db.write().await?;
        let enrollment = consume_row(
            &mut tx,
            self.db.scope(),
            "code",
            "pending",
            secret_hash,
            Some(host),
            now,
            token,
        )
        .await?;
        tx.commit().await?;
        Ok(enrollment)
    }

    pub(super) async fn device_by_user_code(
        &self,
        user_code_hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments
             WHERE scope_id = ?1 AND user_code_hash = ?2 AND kind = 'device'
               AND status = 'pending' AND expires_at > ?3"
        ))
        .bind(self.db.scope())
        .bind(user_code_hash)
        .bind(ts::enc(now))
        .fetch_optional(&mut *self.db.read().await?)
        .await?
        .as_ref()
        .map(enrollment_from)
        .transpose()
    }

    pub(super) async fn decide_device(
        &self,
        id: EnrollmentId,
        approve: bool,
        role: Option<crate::domain::OperatorRole>,
        now: OffsetDateTime,
    ) -> StoreResult<Option<Enrollment>> {
        let now = ts::enc(now);
        let (status, approved_at) = if approve {
            ("approved", Some(now.clone()))
        } else {
            ("denied", None)
        };
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "UPDATE enrollments SET status = ?2, approved_at = ?3,
                    role = CASE WHEN purpose = 'operator' AND ?2 = 'approved'
                                THEN COALESCE(?6, 'device') END
             WHERE scope_id = ?1 AND id = ?4 AND kind = 'device' AND status = 'pending'
               AND expires_at > ?5
             RETURNING ",
            enrollment_cols!()
        ))
        .bind(self.db.scope())
        .bind(status)
        .bind(approved_at)
        .bind(id.to_string())
        .bind(&now)
        .bind(role.map(|r| r.as_str()))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.as_ref().map(enrollment_from).transpose()
    }

    pub(super) async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        interval: time::Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        let mut tx = self.db.write().await?;
        let last: Option<Option<String>> = sqlx::query_scalar(
            "SELECT last_polled_at FROM enrollments
              WHERE scope_id = ?1 AND secret_hash = ?2 AND kind = 'device'",
        )
        .bind(self.db.scope())
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Some(t)) = last
            && ts::dec(&t)? > now - interval
        {
            tx.commit().await?;
            return Ok(PollOutcome::SlowDown);
        }
        let outcome = self
            .poll_device_in(&mut tx, secret_hash, now, token)
            .await?;
        // Only a `Pending` answer starts the interval, as the CLI keeps polling after it.
        sqlx::query(
            "UPDATE enrollments SET last_polled_at = ?3
              WHERE scope_id = ?1 AND secret_hash = ?2 AND kind = 'device'",
        )
        .bind(self.db.scope())
        .bind(secret_hash)
        .bind((outcome == PollOutcome::Pending).then(|| ts::enc(now)))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    async fn poll_device_in(
        &self,
        tx: &mut SqliteConnection,
        secret_hash: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        if let Some(e) = consume_row(
            tx,
            self.db.scope(),
            "device",
            "approved",
            secret_hash,
            None,
            now,
            token,
        )
        .await?
        {
            return Ok(PollOutcome::Consumed(e));
        }
        let row = sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments WHERE scope_id = ?1 AND secret_hash = ?2 AND kind = 'device'"
        ))
        .bind(self.db.scope())
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(PollOutcome::Expired);
        };
        let e = enrollment_from(&row)?;
        Ok(poll_state(&e, now))
    }

    pub(super) async fn cancel_enrollment(
        &self,
        id: EnrollmentId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let in_scope = self.db.scope();
        let mut tx = self.db.write().await?;
        let found: Option<String> = sqlx::query_scalar(
            "UPDATE enrollments SET status = 'denied'
             WHERE scope_id = ?1 AND id = ?2 AND status = 'pending' AND expires_at > ?3
             RETURNING id",
        )
        .bind(in_scope)
        .bind(id.to_string())
        .bind(ts::enc(now))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(found.is_some())
    }

    pub(super) async fn list_pending_enrollments(
        &self,
        now: OffsetDateTime,
    ) -> StoreResult<Vec<Enrollment>> {
        sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments
             WHERE scope_id = ?1 AND status = 'pending' AND expires_at > ?2
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(self.db.scope())
        .bind(ts::enc(now))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(enrollment_from)
        .collect()
    }

    pub(super) async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        sqlx::query(
            "SELECT s.id, s.name, s.state, s.created_at
               FROM token_grants g /* unscoped: grants */ JOIN scopes s ON s.id = g.scope_id
              WHERE g.token_id = ?1 AND s.state = 'active'
              ORDER BY s.name",
        )
        .bind(token.to_string())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(scope_from)
        .collect()
    }

    pub(super) async fn listed_token_scopes(
        &self,
    ) -> StoreResult<HashMap<TokenId, Vec<ScopeInfo>>> {
        let rows = sqlx::query(
            "SELECT g.token_id, s.id, s.name, s.state, s.created_at
               FROM token_grants g /* unscoped: grants */
               JOIN scopes s ON s.id = g.scope_id
               JOIN tokens t /* unscoped: server-level */ ON t.id = g.token_id
              WHERE t.revoked_at IS NULL AND s.state = 'active' AND t.kind = 'agent'
                AND EXISTS (SELECT 1 FROM token_grants h /* unscoped: grants */
                             WHERE h.token_id = t.id AND h.scope_id = ?1)
              ORDER BY g.token_id, s.name",
        )
        .bind(self.db.scope())
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out: HashMap<TokenId, Vec<ScopeInfo>> = HashMap::new();
        for row in &rows {
            let token: TokenId = uuid_of(row.try_get("token_id")?)?;
            out.entry(token).or_default().push(scope_from(row)?);
        }
        Ok(out)
    }

    pub(super) async fn check_token_scopes(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<VerifiedToken>> {
        // `check_token`'s conditions, joined to every active grant: when the token passes,
        // this handle's scope is one of the rows, so no rows means `check_token`'s `None`.
        let rows = sqlx::query(
            "SELECT t.id AS token_id, t.label AS token_label, t.kind AS token_kind,
                    t.role AS token_role, s.id, s.name, s.state, s.created_at
               FROM tokens t /* unscoped: server-level, checked where granted */
               JOIN token_grants g /* unscoped: grants */ ON g.token_id = t.id
               JOIN scopes s /* unscoped: the scopes */ ON s.id = g.scope_id
              WHERE t.hash = ?2 AND t.revoked_at IS NULL AND s.state = 'active'
                AND (t.expires_at IS NULL OR t.expires_at > ?3)
                AND EXISTS (SELECT 1 FROM token_grants h /* unscoped: grants */
                             WHERE h.token_id = t.id AND h.scope_id = ?1)
                AND EXISTS (SELECT 1 FROM scopes c /* unscoped: the scopes */
                             WHERE c.id = ?1 AND c.state = 'active')
              ORDER BY s.name",
        )
        .bind(self.db.scope())
        .bind(hash)
        .bind(ts::enc(now))
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let role: Option<&str> = first.try_get("token_role")?;
        Ok(Some(VerifiedToken {
            id: uuid_of(first.try_get("token_id")?)?,
            label: first.try_get("token_label")?,
            kind: parse_text::<TokenKind>(first.try_get("token_kind")?)?,
            role: role.map(parse_text).transpose()?,
            scopes: rows.iter().map(scope_from).collect::<StoreResult<_>>()?,
        }))
    }

    pub(super) async fn grant_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let token_known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tokens /* unscoped: server-level */ WHERE id = ?1)",
        )
        .bind(token.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if !token_known {
            return Err(StoreError::NotFound("token"));
        }
        let scope_known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM scopes /* unscoped: the scopes */ WHERE id = ?1)",
        )
        .bind(scope.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if !scope_known {
            return Err(StoreError::NotFound("scope"));
        }
        let added = sqlx::query(
            "INSERT INTO token_grants (token_id, scope_id, granted_at) /* unscoped: grants */
             VALUES (?2, ?1, ?3) ON CONFLICT (token_id, scope_id) DO NOTHING",
        )
        .bind(scope.to_string())
        .bind(token.to_string())
        .bind(ts::enc(now))
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        tx.commit().await?;
        Ok(added)
    }

    pub(super) async fn revoke_token_scope(
        &self,
        token: TokenId,
        scope: ScopeId,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let grants: Vec<String> = sqlx::query_scalar(
            "SELECT scope_id FROM token_grants /* unscoped: grants */ WHERE token_id = ?1",
        )
        .bind(token.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let scope = scope.to_string();
        if !grants.contains(&scope) {
            return Ok(false);
        }
        if grants.len() == 1 {
            return Err(StoreError::LastGrant);
        }
        sqlx::query(
            "DELETE FROM token_grants /* unscoped: grants */ WHERE token_id = ?1 AND scope_id = ?2",
        )
        .bind(token.to_string())
        .bind(&scope)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }
}
