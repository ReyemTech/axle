//! The `needs_you` area: the Needs you cards the human snoozed or dismissed
//! (`needs_you_hides`). Which cards exist is computed on each read (`ui::needs`); only the
//! human's hides are stored.

use time::OffsetDateTime;

/// A snoozed or dismissed Needs you card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedsYouHide {
    /// `kind:subject`, e.g. `ci-failing:<task id>`, `reply:<message id>`.
    pub card_key: String,
    /// The card's fingerprint when it was hidden: the hide stops applying once the card's
    /// situation (and so its fingerprint) changes.
    pub fingerprint: String,
    /// When a snooze ends; `None` for a dismissal.
    pub until: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

impl NeedsYouHide {
    /// Whether this hide is a snooze still running at `now` or a dismissal (fingerprint
    /// aside).
    pub fn live_at(&self, now: OffsetDateTime) -> bool {
        self.until.is_none_or(|u| u > now)
    }
}
