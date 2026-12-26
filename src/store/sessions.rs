//! The session prune: one-shot harness runs (`codex review`, `codex exec`) that registered a
//! session, did nothing and exited leave a dead session behind each. The prune hides such
//! sessions from every session list and later deletes them.
//!
//! A session is **empty** when nothing durable points at it: it never owned or created a
//! task, never acted on one (`task_events`), never sent a message, has no per-session
//! recipient or ack row, no delegation, no handoff (either side), no pending wake and no
//! pinned task workspace. Its own bookkeeping (last tool, runtime, wake log, limit
//! accounts, served skills) goes with it. A session with usage records is hidden but never purged: usage
//! history is kept. Nor is the newest session of an (agent, token) purged while it holds the
//! machine's host name (`HOST_RECENT` after its last heartbeat, which `host_uses` and the
//! host clash check read), or ever on an agent a rename folded an old host name into (that
//! name stays reserved through it).

use time::{Duration, OffsetDateTime};

use crate::domain::SessionId;

/// A dead, empty session is hidden from session lists once it has not been heard from
/// (heartbeat or tool call) for this long.
pub const IDLE_SESSION_HIDE: Duration = Duration::hours(6);
/// A hidden session not heard from for this long is deleted.
pub const IDLE_SESSION_PURGE: Duration = Duration::hours(24);

/// What one prune round did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionPrune {
    /// Sessions newly hidden.
    pub hidden: u64,
    /// Hidden sessions deleted.
    pub purged: u64,
}

/// A skill a session was served (`skill_get`, the MCP Skills extension), at the commit and
/// digest it was served at (`service::skills::digest`). Written once, when first served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSkill {
    pub session: SessionId,
    /// The source's `owner/repo`.
    pub source: String,
    pub name: String,
    pub commit: String,
    pub digest: String,
    pub served_at: OffsetDateTime,
}
