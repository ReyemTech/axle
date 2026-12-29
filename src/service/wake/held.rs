//! Wakes held for a session that stopped heartbeating (a laptop asleep): the owner's wakes
//! are deferred into `pending_wakes` instead of skipped, and go out on the first tick after
//! it heartbeats again. A held row expires `AXL_WAKE_HOLD_HOURS` after its newest trigger or
//! the session's last heartbeat, whichever is later; rows held for a live session (paused
//! wake-ups, quiet hours, busy, a cap) never expire.

use time::OffsetDateTime;

use crate::domain::SessionId;
use crate::store::{PendingWake, StoreResult};

use super::{OFFLINE, WakeService};

impl WakeService {
    /// Whether an offline session's wake is held rather than skipped.
    pub(super) fn holds_offline(&self) -> bool {
        self.wake_hold.is_some()
    }

    /// The last heartbeat of `session` when it is offline (has a wake channel but stopped
    /// heartbeating) and holding is on; `None` while it is reachable.
    pub(super) async fn offline_since(
        &self,
        session: SessionId,
        now: OffsetDateTime,
    ) -> StoreResult<Option<OffsetDateTime>> {
        if self.wake_hold.is_none() {
            return Ok(None);
        }
        let Some(s) = self.store.get_session(session).await? else {
            return Ok(None);
        };
        Ok((self.channel_gap(&s, now).await? == Some(OFFLINE)).then_some(s.last_heartbeat_at))
    }

    /// When `row`, held for a session offline since `beat`, expires.
    pub(super) fn held_until(
        &self,
        row: &PendingWake,
        beat: Option<OffsetDateTime>,
    ) -> Option<OffsetDateTime> {
        Some(row.at.max(beat?) + self.wake_hold?)
    }
}
