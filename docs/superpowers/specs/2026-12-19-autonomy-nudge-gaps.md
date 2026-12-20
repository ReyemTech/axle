# Autonomy nudge gaps

## Problem
Autonomy can resume an idle task holder, but a session may finish a turn without recording progress, or remain marked busy while tool activity has stopped. The first case needs a brief, once-per-turn reminder. The second needs a quiet, informational Needs you hint before the ordinary idle nudge path.

## Behavior
- On an accepted Busy → Idle transition, if autonomy is enabled, remind the session when it still owns claimed tasks with no task post, push, or status change during that turn. Claims created during the turn are excluded. Reminders are idempotent per session/turn and rate limited; they do not create a task post, wake, or resume nudge.
- For a busy session whose last tool activity is older than the configured threshold, surface an informational hint on its still-claimed tasks. The hint clears on activity, idle, ownership loss, or autonomy being disabled. Active delegations suppress it. It does not change status or escalate.
- Existing idle nudges and their configured maximum remain the only path to human escalation.

## Configuration
Add `work.autonomy_reminder_minutes` and `work.autonomy_busy_minutes`, default 15 and bounded 1–240. Both features are off when autonomy is off.

## Reliability
Turn reports remain fail-open. Store-side acceptance and idempotency must handle repeated, stale, and racing reports consistently in SQLite and Postgres.
