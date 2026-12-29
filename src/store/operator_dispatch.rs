use time::OffsetDateTime;

use crate::domain::{TaskId, TokenId};

use super::NewRun;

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

/// A durable destination assignment made in the same transaction as starting a backlog
/// task. Session delivery remains asynchronous through the pending wake effect queue.
#[derive(Debug, Clone)]
pub enum BacklogDispatchAssignment {
    Session {
        session: crate::domain::SessionId,
        at: time::OffsetDateTime,
        live_since: time::OffsetDateTime,
        idle_before: time::OffsetDateTime,
        token: TokenId,
        request_id: uuid::Uuid,
    },
    Fleet {
        run: NewRun,
        token: TokenId,
        request_id: uuid::Uuid,
    },
}
