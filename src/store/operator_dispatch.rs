use time::OffsetDateTime;

use crate::domain::{TaskId, TokenId};

/// An operator's dispatch request, scoped by the authenticating token and client request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorTaskDispatch {
    pub token: TokenId,
    pub request_id: uuid::Uuid,
    pub task: TaskId,
    /// Canonical JSON encoding of the validated request target.
    pub payload: String,
    pub completed: bool,
    pub created_at: OffsetDateTime,
}
