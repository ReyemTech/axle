# Needs you, step 4: snooze and dismiss — implementation plan

> Step 4 of 4 of `docs/superpowers/specs/2026-12-04-needs-you-triage-design.md`
> (task axl-7c5f765d), section "Snooze and dismiss (C)" and answers 5 and 6.
> Stacked on step 3 (PR #166, `feat/axl-e61fb19c-compact-strip`).

**Goal:** every Needs you card can be snoozed (1 hour, 4 hours, tomorrow 09:00, 1 week) and
every card but Reply dismissed. A hidden card comes back when its snooze ends or its situation
changes (its fingerprint). Hidden cards are left out of every count; the strip says
"(N snoozed)" and `/ui/needs` lists them in collapsed Snoozed and Dismissed sections with
Unsnooze and Restore.

**Architecture:**

- Store area `needs_you`: table `needs_you_hides` (`card_key` primary key, `fingerprint`,
  `until` NULL for dismissed, `created_at`). Methods `set_needs_you_hide`,
  `clear_needs_you_hide`, `needs_you_hides`, `prune_needs_you_hides`. Set and clear take an
  optional task event and write it in the same transaction (`insert_event`), so history and
  the hide agree. Times come from the clock.
- Each `NeedCard` gets `key` (`kind:subject`), `fingerprint` (a short SHA-256 of the fields
  the spec names per kind) and `about` (the task it is about, for the history event).
- `Needs::load` builds the cards, reads the hides and splits them into shown, snoozed and
  dismissed. A hide applies while the fingerprint matches and, for a snooze, `until` is in
  the future. Every count (strip, page, top bar) uses the shown cards only.
- **Prune: lazily on read.** `Needs::load` deletes hide rows that no longer hide anything
  (no such card, a different fingerprint, or a snooze that ended), guarded on the row's
  `created_at` so a hide set meanwhile is never lost. No new tick.
- Actions: `POST /ui/needs/hide` (`key`, `fingerprint`, `for` = `1h|4h|tomorrow|1w|dismiss`,
  `back`) and `POST /ui/needs/unhide` (`key`, `back`), CSRF like every POST, returning via
  `back`. Reply refuses `dismiss`: its own Archive (the inbox dismissal, relabelled) stays.
- Stalled: the old `stall_dismissals` rows move into `needs_you_hides` (key
  `stalled:<kind>:<id>`, fingerprint `before:<dismissed_at>`, which matches while the last
  activity is not after it, the old rule), the table is dropped, and the old route, store
  methods and the filter in `service::stalls` go. Stalled keeps one Dismiss, the new one.
- New history kinds `needs_you_hidden` and `needs_you_restored`; they are not activity for
  stalls and are ignored for routing.

## Tasks (tests first in each)

1. **Store** (`tests/store_needs_you.rs`, `store_matrix!`): set replaces a hide; clear
   reports whether one was there; list; prune deletes only the rows given, unchanged since;
   set and clear with an event write it. Migration both backends, archive spec, merge
   references, metered and pausing-store delegates.
2. **Migration** (`tests/migrations.rs` / `tests/store_archive.rs`): stall dismissals are
   copied into `needs_you_hides`; the archive spec lists the new table and drops the old one.
3. **Cards** (`src/ui/needs.rs`): key, fingerprint and task per kind; `Needs::load` with the
   split and the lazy prune; counts from shown cards.
4. **UI** (`tests/ui/needs.rs`, `tests/ui/stalls.rs`): snooze hides a card and it comes back
   after `until`; dismiss hides until the fingerprint changes (a new plan, a new head SHA);
   Reply has Snooze and Archive but no Dismiss; Unsnooze and Restore; counts and
   "(N snoozed)"; history events; the stalled dismissal through the new table; CSRF.
5. **Docs**: `docs/web-ui.md`.
6. **Verify**: targeted tests, `cargo test --test migrations --test store_archive --test ui`,
   Postgres store tests, `cargo fmt --check`, clippy with `pg-tests`.
