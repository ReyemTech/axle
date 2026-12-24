//! Tokens and enrollments (one-time codes and the device flow).

use std::collections::HashMap;

use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::domain::{
    Enrollment, EnrollmentId, EnrollmentStatus, ScopeId, ScopeInfo, TokenId, TokenInfo, TokenKind,
};
use crate::store::{
    NewEnrollment, NewToken, OperatorToken, PollOutcome, ScopeKeyKind, StoreError, StoreResult,
    VerifiedToken, enrollment_token_label,
};

use super::PostgresStore;
use super::common::{begin, drop_scope_key, insert_token_row, opt_id, parse_text, put_scope_key};
use super::scopes::scope_from;

fn token_from(row: &PgRow) -> StoreResult<TokenInfo> {
    Ok(TokenInfo {
        id: row.try_get::<Uuid, _>("id")?.into(),
        label: row.try_get("label")?,
        created_at: row.try_get("created_at")?,
        last_used_at: row.try_get("last_used_at")?,
        revoked_at: row.try_get("revoked_at")?,
        replaced_by: row
            .try_get::<Option<Uuid>, _>("replaced_by")?
            .map(Into::into),
    })
}

/// The columns `enrollment_from` reads (a macro so queries can `concat!` it statically).
macro_rules! enrollment_cols {
    () => {
        "id, kind, purpose, label, host, status, token_id, created_at, expires_at, approved_at, \
         requester_ip"
    };
}

fn enrollment_from(row: &PgRow) -> StoreResult<Enrollment> {
    Ok(Enrollment {
        id: row.try_get::<Uuid, _>("id")?.into(),
        kind: parse_text(row.try_get("kind")?)?,
        purpose: parse_text(row.try_get("purpose")?)?,
        label: row.try_get("label")?,
        host: row.try_get("host")?,
        status: parse_text(row.try_get("status")?)?,
        token_id: opt_id(row, "token_id")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        approved_at: row.try_get("approved_at")?,
        requester_ip: row.try_get("requester_ip")?,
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
/// caller's transaction (the guarded UPDATE takes the row lock, so a racing request re-checks
/// the guard after the winner commits and finds nothing). Only when it returns a row is the
/// token inserted and linked (the label comes from that row), so a lost race creates nothing.
async fn poll_device_in(
    tx: &mut PgConnection,
    secret_hash: &str,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<PollOutcome> {
    if let Some(e) = consume_row(tx, "device", "approved", secret_hash, None, now, token).await? {
        return Ok(PollOutcome::Consumed(e));
    }
    let row = sqlx::query(concat!(
        "SELECT ",
        enrollment_cols!(),
        " FROM enrollments WHERE secret_hash = $1 AND kind = 'device'"
    ))
    .bind(secret_hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(PollOutcome::Expired);
    };
    Ok(poll_state(&enrollment_from(&row)?, now))
}

async fn consume_row(
    tx: &mut PgConnection,
    kind: &str,
    from_status: &str,
    secret_hash: &str,
    host: Option<&str>,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<Option<Enrollment>> {
    let Some(row) = sqlx::query(concat!(
        "UPDATE enrollments SET status = 'consumed', host = COALESCE($1, host)
         WHERE secret_hash = $2 AND kind = $3 AND status = $4 AND expires_at > $5
           AND purpose = $6
         RETURNING ",
        enrollment_cols!()
    ))
    .bind(host)
    .bind(secret_hash)
    .bind(kind)
    .bind(from_status)
    .bind(now)
    .bind(token.purpose.as_str())
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let mut e = enrollment_from(&row)?;
    insert_token_row(tx, token.id, &enrollment_token_label(&e), token.hash, now).await?;
    if e.purpose == crate::domain::EnrollmentPurpose::Node {
        super::fleet::insert_node_in(
            tx,
            crate::domain::FleetNodeId::new(),
            &e.host,
            token.id,
            now,
        )
        .await?;
    }
    if e.purpose == crate::domain::EnrollmentPurpose::Operator {
        // The role the approval chose; a paired phone (a code) is always a `device`.
        sqlx::query(
            "UPDATE tokens SET kind = 'operator',
                    role = COALESCE((SELECT role FROM enrollments WHERE id = $1), 'device')
              WHERE id = $2",
        )
        .bind(e.id.as_uuid())
        .bind(token.id.as_uuid())
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE enrollments SET token_id = $1 WHERE id = $2")
        .bind(token.id.as_uuid())
        .bind(e.id.as_uuid())
        .execute(&mut *tx)
        .await?;
    e.token_id = Some(token.id);
    Ok(Some(e))
}

impl PostgresStore {
    pub(super) async fn insert_token(
        &self,
        id: TokenId,
        label: &str,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        insert_token_row(&mut tx, id, label, hash, now).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn check_token(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TokenId>> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tokens t WHERE hash = $1 AND revoked_at IS NULL
                AND (expires_at IS NULL OR expires_at > $2)
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = t.id AND g.scope_id = axl_current_scope())
                AND EXISTS (SELECT 1 FROM scopes s
                             WHERE s.id = axl_current_scope() AND s.state = 'active')",
        )
        .bind(hash)
        .bind(now)
        .fetch_optional(&mut *self.db.read().await?)
        .await?;
        Ok(id.map(Into::into))
    }

    pub(super) async fn stamp_token_used(
        &self,
        id: TokenId,
        now: OffsetDateTime,
    ) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE tokens t SET last_used_at = $1
              WHERE id = $2 AND revoked_at IS NULL
                AND (last_used_at IS NULL OR last_used_at < $1)
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = t.id AND g.scope_id = axl_current_scope())",
        )
        .bind(now)
        .bind(id.as_uuid())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let hash: Option<String> = sqlx::query_scalar(
            "UPDATE tokens t SET revoked_at = COALESCE(revoked_at, $1) WHERE id = $2
                AND EXISTS (SELECT 1 FROM token_grants g
                             WHERE g.token_id = t.id AND g.scope_id = axl_current_scope())
             RETURNING hash",
        )
        .bind(now)
        .bind(id.as_uuid())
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
                             WHERE g.token_id = t.id AND g.scope_id = axl_current_scope())
             ORDER BY created_at, id",
        )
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
                             WHERE g.token_id = t.id AND g.scope_id = axl_current_scope())
             ORDER BY created_at, id",
        )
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
        let mut tx = begin(&self.db).await?;
        sqlx::query(
            "UPDATE enrollments SET status = 'expired'
             WHERE status IN ('pending', 'approved') AND expires_at <= $1",
        )
        .bind(e.now)
        .execute(&mut *tx)
        .await?;
        let cutoff = e.now - Duration::days(1);
        sqlx::query(
            "DELETE FROM scope_keys
              WHERE (kind = 'enroll_secret' AND hash IN
                        (SELECT secret_hash FROM enrollments WHERE expires_at < $1))
                 OR (kind = 'enroll_user_code' AND hash IN
                        (SELECT user_code_hash FROM enrollments
                          WHERE expires_at < $1 AND user_code_hash IS NOT NULL))",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM enrollments WHERE expires_at < $1")
            .bind(cutoff)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO enrollments (id, kind, secret_hash, user_code_hash, label, host, status,
                                      created_at, expires_at, requester_ip, purpose)
             VALUES ($1, $2, $3, $4, $5, $6, 'pending', $7, $8, $9, $10)",
        )
        .bind(e.id.as_uuid())
        .bind(e.kind.as_str())
        .bind(e.secret_hash)
        .bind(e.user_code_hash)
        .bind(e.label)
        .bind(e.host)
        .bind(e.now)
        .bind(e.expires_at)
        .bind(e.requester_ip)
        .bind(e.purpose.as_str())
        .execute(&mut *tx)
        .await?;
        put_scope_key(&mut tx, ScopeKeyKind::EnrollSecret, e.secret_hash).await?;
        if let Some(user_code) = e.user_code_hash {
            put_scope_key(&mut tx, ScopeKeyKind::EnrollUserCode, user_code).await?;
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
        let mut tx = begin(&self.db).await?;
        let enrollment = consume_row(
            &mut tx,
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
             WHERE user_code_hash = $1 AND kind = 'device' AND status = 'pending'
               AND expires_at > $2"
        ))
        .bind(user_code_hash)
        .bind(now)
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
        let (status, approved_at) = if approve {
            ("approved", Some(now))
        } else {
            ("denied", None)
        };
        let mut tx = self.db.write().await?;
        let row = sqlx::query(concat!(
            "UPDATE enrollments SET status = $1, approved_at = $2,
                    role = CASE WHEN purpose = 'operator' AND $1 = 'approved'
                                THEN COALESCE($5, 'device') END
             WHERE id = $3 AND kind = 'device' AND status = 'pending' AND expires_at > $4
             RETURNING ",
            enrollment_cols!()
        ))
        .bind(status)
        .bind(approved_at)
        .bind(id.as_uuid())
        .bind(now)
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
        interval: Duration,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        let mut tx = begin(&self.db).await?;
        // `FOR UPDATE`: concurrent polls of one code (on any replica) take turns, so the
        // second sees the first's stamp.
        let last: Option<Option<OffsetDateTime>> = sqlx::query_scalar(
            "SELECT last_polled_at FROM enrollments
              WHERE secret_hash = $1 AND kind = 'device' FOR UPDATE",
        )
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(Some(t)) = last
            && t > now - interval
        {
            tx.commit().await?;
            return Ok(PollOutcome::SlowDown);
        }
        let outcome = poll_device_in(&mut tx, secret_hash, now, token).await?;
        // Only a `Pending` answer starts the interval, as the CLI keeps polling after it.
        sqlx::query(
            "UPDATE enrollments SET last_polled_at = $2
              WHERE secret_hash = $1 AND kind = 'device'",
        )
        .bind(secret_hash)
        .bind((outcome == PollOutcome::Pending).then_some(now))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    pub(super) async fn cancel_enrollment(
        &self,
        id: EnrollmentId,
        now: OffsetDateTime,
    ) -> StoreResult<bool> {
        let mut tx = self.db.write().await?;
        let found: Option<Uuid> = sqlx::query_scalar(
            "UPDATE enrollments SET status = 'denied'
             WHERE id = $1 AND status = 'pending' AND expires_at > $2
             RETURNING id",
        )
        .bind(id.as_uuid())
        .bind(now)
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
             WHERE status = 'pending' AND expires_at > $1
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(now)
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(enrollment_from)
        .collect()
    }

    pub(super) async fn token_scopes(&self, token: TokenId) -> StoreResult<Vec<ScopeInfo>> {
        sqlx::query(
            "SELECT s.id, s.name, s.state, s.created_at
               FROM token_grants g JOIN scopes s ON s.id = g.scope_id
              WHERE g.token_id = $1 AND s.state = 'active'
              ORDER BY s.name",
        )
        .bind(token.as_uuid())
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(scope_from)
        .collect()
    }

    pub(super) async fn listed_token_scopes(
        &self,
    ) -> StoreResult<HashMap<TokenId, Vec<ScopeInfo>>> {
        // `token_grants` has no row-level security: the EXISTS is the scope boundary.
        let rows = sqlx::query(
            "SELECT g.token_id, s.id, s.name, s.state, s.created_at
               FROM token_grants g
               JOIN scopes s ON s.id = g.scope_id
               JOIN tokens t ON t.id = g.token_id
              WHERE t.revoked_at IS NULL AND s.state = 'active' AND t.kind = 'agent'
                AND EXISTS (SELECT 1 FROM token_grants h
                             WHERE h.token_id = t.id AND h.scope_id = axl_current_scope())
              ORDER BY g.token_id, s.name",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let mut out: HashMap<TokenId, Vec<ScopeInfo>> = HashMap::new();
        for row in &rows {
            let token: TokenId = row.try_get::<Uuid, _>("token_id")?.into();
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
               FROM tokens t
               JOIN token_grants g ON g.token_id = t.id
               JOIN scopes s ON s.id = g.scope_id
              WHERE t.hash = $1 AND t.revoked_at IS NULL AND s.state = 'active'
                AND (t.expires_at IS NULL OR t.expires_at > $2)
                AND EXISTS (SELECT 1 FROM token_grants h
                             WHERE h.token_id = t.id AND h.scope_id = axl_current_scope())
                AND EXISTS (SELECT 1 FROM scopes c
                             WHERE c.id = axl_current_scope() AND c.state = 'active')
              ORDER BY s.name",
        )
        .bind(hash)
        .bind(now)
        .fetch_all(&mut *self.db.read().await?)
        .await?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let role: Option<&str> = first.try_get("token_role")?;
        Ok(Some(VerifiedToken {
            id: first.try_get::<Uuid, _>("token_id")?.into(),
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
        // The token's row lock serialises grant changes of one token.
        let token_known: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM tokens WHERE id = $1 FOR UPDATE")
                .bind(token.as_uuid())
                .fetch_optional(&mut *tx)
                .await?;
        if token_known.is_none() {
            return Err(StoreError::NotFound("token"));
        }
        let scope_known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scopes WHERE id = $1)")
                .bind(scope.as_uuid())
                .fetch_one(&mut *tx)
                .await?;
        if !scope_known {
            return Err(StoreError::NotFound("scope"));
        }
        let added = sqlx::query(
            "INSERT INTO token_grants (token_id, scope_id, granted_at) VALUES ($1, $2, $3)
             ON CONFLICT (token_id, scope_id) DO NOTHING",
        )
        .bind(token.as_uuid())
        .bind(scope.as_uuid())
        .bind(now)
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
        // The token's row lock serialises grant changes of one token, so two revokes cannot
        // each see the other's grant and leave none.
        sqlx::query("SELECT id FROM tokens WHERE id = $1 FOR UPDATE")
            .bind(token.as_uuid())
            .fetch_optional(&mut *tx)
            .await?;
        let grants: Vec<Uuid> =
            sqlx::query_scalar("SELECT scope_id FROM token_grants WHERE token_id = $1")
                .bind(token.as_uuid())
                .fetch_all(&mut *tx)
                .await?;
        if !grants.contains(&scope.as_uuid()) {
            return Ok(false);
        }
        if grants.len() == 1 {
            return Err(StoreError::LastGrant);
        }
        sqlx::query("DELETE FROM token_grants WHERE token_id = $1 AND scope_id = $2")
            .bind(token.as_uuid())
            .bind(scope.as_uuid())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }
}
