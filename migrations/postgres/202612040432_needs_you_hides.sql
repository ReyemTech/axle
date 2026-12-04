-- Needs you: cards the human snoozed or dismissed (docs/superpowers/specs/
-- 2026-12-04-needs-you-triage-design.md, "Snooze and dismiss"). Postgres flavour. Kept in
-- step with migrations/sqlite/202612040432_needs_you_hides.sql.
--
-- `card_key` is `kind:subject` (`ci-failing:<task id>`, `reply:<message id>`,
-- `stalled:<task|delegation>:<id>`). A hide applies while the card's current fingerprint
-- equals `fingerprint` and, for a snooze, until `until`; NULL `until` means dismissed.
CREATE TABLE needs_you_hides (
    card_key    TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    until       timestamptz,
    created_at  timestamptz NOT NULL
);

-- Stalled cards' dismissals move here. The fingerprint `before:<time>` keeps their rule:
-- hidden while the work shows no activity after the dismissal.
INSERT INTO needs_you_hides (card_key, fingerprint, until, created_at)
SELECT 'stalled:' || kind || ':' || target_id::text,
       'before:' || to_char(dismissed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"'),
       NULL, dismissed_at
  FROM stall_dismissals;

DROP TABLE stall_dismissals;
