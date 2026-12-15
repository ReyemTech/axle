//! Owner grant requests and grants (`admin_grants`), so `axl move` and its kin can start,
//! be approved, poll and use a grant on any replica of one database. Only hashes of the
//! device code, the user code and the grant are stored.

use time::OffsetDateTime;
use uuid::Uuid;

/// One owner grant request as stored (`Store::create_admin_grant`) and as the approval page
/// shows it (`Store::pending_admin_grant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminGrantRow {
    pub id: Uuid,
    /// `move`, `host-rename`, `backup` or `github`.
    pub purpose: String,
    pub host: String,
    pub ip: Option<String>,
    pub created_at: OffsetDateTime,
    /// The request ends here unless it was approved.
    pub expires_at: OffsetDateTime,
}

/// What the CLI's poll of a grant request found (`Store::poll_admin_grant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminGrantPolled {
    Pending,
    Denied,
    /// Unknown, expired, or its grant already handed out.
    Expired,
    /// The poll that won: the approved request now holds the grant; its purpose.
    Issued(String),
}
