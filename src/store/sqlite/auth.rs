//! Tokens and enrollments (one-time codes and the device flow).

use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};
use time::{Duration as TimeDuration, OffsetDateTime};

use crate::domain::{Enrollment, EnrollmentId, EnrollmentStatus, TokenId, TokenInfo};
use crate::store::{
    NewEnrollment, NewToken, PollOutcome, StoreError, StoreResult, enrollment_token_label,
};

use super::SqliteStore;
use super::common::{opt_uuid, parse_text, ts, uuid_of};

/// The columns `enrollment_from` reads (a macro so queries can `concat!` it statically).
macro_rules! enrollment_cols {
    () => {
        "id, kind, label, host, status, token_id, created_at, expires_at, approved_at, requester_ip"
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
async fn consume_row(
    tx: &mut SqliteConnection,
    kind: &str,
    from_status: &str,
    secret_hash: &str,
    host: Option<&str>,
    now: OffsetDateTime,
    token: &NewToken<'_>,
) -> StoreResult<Option<Enrollment>> {
    let now = ts::enc(now);
    let Some(row) = sqlx::query(concat!(
        "UPDATE enrollments SET status = 'consumed', host = COALESCE(?, host)
         WHERE secret_hash = ? AND kind = ? AND status = ? AND expires_at > ?
         RETURNING ",
        enrollment_cols!()
    ))
    .bind(host)
    .bind(secret_hash)
    .bind(kind)
    .bind(from_status)
    .bind(&now)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let mut e = enrollment_from(&row)?;
    sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES (?, ?, ?, ?)")
        .bind(token.id.to_string())
        .bind(enrollment_token_label(&e))
        .bind(token.hash)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE enrollments SET token_id = ? WHERE id = ?")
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
        sqlx::query("INSERT INTO tokens (id, label, hash, created_at) VALUES (?, ?, ?, ?)")
            .bind(id.to_string())
            .bind(label)
            .bind(hash)
            .bind(ts::enc(now))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn use_token(
        &self,
        hash: &str,
        now: OffsetDateTime,
    ) -> StoreResult<Option<TokenId>> {
        let mut tx = self.db.write().await?;
        let id: Option<String> = sqlx::query_scalar(
            "UPDATE tokens SET last_used_at = ? WHERE hash = ? AND revoked_at IS NULL
             RETURNING id",
        )
        .bind(ts::enc(now))
        .bind(hash)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        id.as_deref().map(uuid_of).transpose()
    }

    pub(super) async fn revoke_token(&self, id: TokenId, now: OffsetDateTime) -> StoreResult<()> {
        let mut tx = self.db.write().await?;
        let found: Option<String> = sqlx::query_scalar(
            "UPDATE tokens SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? RETURNING id",
        )
        .bind(ts::enc(now))
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        found.map(|_| ()).ok_or(StoreError::NotFound("token"))
    }

    pub(super) async fn list_tokens(&self) -> StoreResult<Vec<TokenInfo>> {
        sqlx::query(
            "SELECT id, label, created_at, last_used_at, revoked_at, replaced_by FROM tokens
             ORDER BY created_at, id",
        )
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(token_from)
        .collect()
    }

    pub(super) async fn insert_enrollment(&self, e: &NewEnrollment<'_>) -> StoreResult<()> {
        let now = ts::enc(e.now);
        let mut tx = self.db.write().await?;
        sqlx::query(
            "UPDATE enrollments SET status = 'expired'
             WHERE status IN ('pending', 'approved') AND expires_at <= ?",
        )
        .bind(&now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM enrollments WHERE expires_at < ?")
            .bind(ts::enc(e.now - TimeDuration::days(1)))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO enrollments (id, kind, secret_hash, user_code_hash, label, host, status,
                                      created_at, expires_at, requester_ip)
             VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?)",
        )
        .bind(e.id.to_string())
        .bind(e.kind.as_str())
        .bind(e.secret_hash)
        .bind(e.user_code_hash)
        .bind(e.label)
        .bind(e.host)
        .bind(&now)
        .bind(ts::enc(e.expires_at))
        .bind(e.requester_ip)
        .execute(&mut *tx)
        .await?;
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
             WHERE user_code_hash = ? AND kind = 'device' AND status = 'pending'
               AND expires_at > ?"
        ))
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
            "UPDATE enrollments SET status = ?, approved_at = ?
             WHERE id = ? AND kind = 'device' AND status = 'pending' AND expires_at > ?
             RETURNING ",
            enrollment_cols!()
        ))
        .bind(status)
        .bind(approved_at)
        .bind(id.to_string())
        .bind(&now)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.as_ref().map(enrollment_from).transpose()
    }

    pub(super) async fn poll_device(
        &self,
        secret_hash: &str,
        now: OffsetDateTime,
        token: &NewToken<'_>,
    ) -> StoreResult<PollOutcome> {
        let mut tx = self.db.write().await?;
        if let Some(e) =
            consume_row(&mut tx, "device", "approved", secret_hash, None, now, token).await?
        {
            tx.commit().await?;
            return Ok(PollOutcome::Consumed(e));
        }
        let row = sqlx::query(concat!(
            "SELECT ",
            enrollment_cols!(),
            " FROM enrollments WHERE secret_hash = ? AND kind = 'device'"
        ))
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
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
        let mut tx = self.db.write().await?;
        let found: Option<String> = sqlx::query_scalar(
            "UPDATE enrollments SET status = 'denied'
             WHERE id = ? AND status = 'pending' AND expires_at > ?
             RETURNING id",
        )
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
             WHERE status = 'pending' AND expires_at > ?
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(ts::enc(now))
        .fetch_all(&mut *self.db.read().await?)
        .await?
        .iter()
        .map(enrollment_from)
        .collect()
    }
}
