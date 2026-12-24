//! Request and outcome types for tokens and enrollments.

use time::OffsetDateTime;

use crate::domain::{
    Enrollment, EnrollmentId, EnrollmentKind, EnrollmentPurpose, OperatorRole, ScopeInfo, TokenId,
    TokenInfo, TokenKind,
};

/// A live token, as every authenticated request reads it (`Store::check_token_scopes`, one
/// read): its id, label, kind and role, and the active scopes it is granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedToken {
    pub id: TokenId,
    pub label: String,
    pub scopes: Vec<ScopeInfo>,
    pub kind: TokenKind,
    /// An operator token's role; `None` for every other kind.
    pub role: Option<OperatorRole>,
}

/// An unrevoked operator token, as the device list on the tokens page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorToken {
    pub info: TokenInfo,
    pub role: Option<OperatorRole>,
}

/// A new enrollment row; `secret_hash` / `user_code_hash` are SHA-256 hex of the secrets.
#[derive(Debug, Clone)]
pub struct NewEnrollment<'a> {
    pub id: EnrollmentId,
    pub kind: EnrollmentKind,
    /// `Node`: redeeming it mints a node token and inserts the node (`store::fleet`).
    pub purpose: EnrollmentPurpose,
    pub secret_hash: &'a str,
    pub user_code_hash: Option<&'a str>,
    pub label: &'a str,
    pub host: &'a str,
    pub requester_ip: Option<&'a str>,
    pub now: OffsetDateTime,
    pub expires_at: OffsetDateTime,
}

/// A token minted by redeeming an enrollment. It carries no label: the store derives it from
/// the enrollment row inside the consuming transaction.
#[derive(Debug, Clone)]
pub struct NewToken<'a> {
    pub id: TokenId,
    pub hash: &'a str,
    /// Only an enrollment of this purpose is redeemed: a node code never mints an agent
    /// token, nor an agent code a node token.
    pub purpose: EnrollmentPurpose,
}

/// What a device-flow poll found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollOutcome {
    Pending,
    /// Polled again sooner than the interval after a `Pending` answer; nothing changed.
    SlowDown,
    Denied,
    Expired,
    /// The poll that won: the enrollment is now consumed and its token created.
    Consumed(Enrollment),
}

/// Label of the token minted for `e`: code `<label> (<host>)`, device `<host> (device login)`.
pub(crate) fn enrollment_token_label(e: &Enrollment) -> String {
    match e.kind {
        EnrollmentKind::Code => format!("{} ({})", e.label, e.host),
        EnrollmentKind::Device => format!("{} (device login)", e.host),
    }
}

tokio::task_local! {
    /// The operator device token a request acts through (`http::operator`): the human's
    /// task events, messages and tasks written while it is set record it as their
    /// `token_id` (NULL for the human otherwise).
    pub static HUMAN_VIA: TokenId;
}

/// The token a write by `actor` records: `token` when the caller gave one, else the
/// operator device the human acts through (`HUMAN_VIA`), else none.
pub fn token_for(actor: crate::domain::Actor, token: Option<TokenId>) -> Option<TokenId> {
    token.or_else(|| {
        matches!(actor, crate::domain::Actor::Human)
            .then(|| HUMAN_VIA.try_with(|t| *t).ok())
            .flatten()
    })
}
