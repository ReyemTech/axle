//! The dependency notice ledger (`dependency_notices`): one row per notice Axle issues when a
//! task reaches a stage, so each is issued exactly once (see `docs/delivery.md`).

use time::OffsetDateTime;

use crate::domain::TaskId;

/// What a notice tells: a dependent that the stage freed it (`unblock`), or a task linked by
/// `relates` or `follow-up` that the stage was reached (`fyi`, never wakes anyone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Unblock,
    Fyi,
}

impl NoticeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeKind::Unblock => "unblock",
            NoticeKind::Fyi => "fyi",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unblock" => Some(NoticeKind::Unblock),
            "fyi" => Some(NoticeKind::Fyi),
            _ => None,
        }
    }
}

/// How the wake of an `unblock` notice went, recorded after commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeWoke {
    /// A wake went out (the owner, or a session routed or announced to).
    Sent,
    /// The task waits in the queue (nobody free, paused, quiet hours) or a wake is deferred.
    Deferred,
    /// Nobody was woken; `reason` says why.
    None,
}

impl NoticeWoke {
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeWoke::Sent => "sent",
            NoticeWoke::Deferred => "deferred",
            NoticeWoke::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "sent" => Some(NoticeWoke::Sent),
            "deferred" => Some(NoticeWoke::Deferred),
            "none" => Some(NoticeWoke::None),
            _ => None,
        }
    }
}

/// The longest wake reason the ledger keeps.
pub const NOTICE_REASON_MAX: usize = 200;

/// The key of a notice in its scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeKey {
    pub dependent: TaskId,
    pub blocker: TaskId,
    /// The stage the blocker reached: `merged`, `released`, `deployed`, `done` or `cancelled`
    /// (`Reached::as_str`).
    pub stage: &'static str,
    pub kind: NoticeKind,
}

/// One row of the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyNotice {
    /// The task told: the dependent freed, or the related task.
    pub dependent: TaskId,
    /// The task that reached the stage.
    pub blocker: TaskId,
    pub stage: String,
    pub kind: NoticeKind,
    /// The stage's release version and URL, capped and cleaned (signal-written data).
    pub version: Option<String>,
    pub url: Option<String>,
    /// `None` for an `fyi` notice, and for an `unblock` notice before its wake is recorded.
    pub woke: Option<NoticeWoke>,
    pub reason: Option<String>,
    pub created_at: OffsetDateTime,
}
