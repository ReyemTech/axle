# Bridge Re-exec Implementation Plan

**Goal** — The bridge switches to a newly installed `axl` in place, keeping the harness's MCP
session, the Axle session and every wake.

**Spec** — [Bridge re-exec](../specs/2026-12-11-bridge-reexec-design.md)

**Tech stack** — Rust, rmcp (stdio transport), Axum SSE, sqlx (SQLite and Postgres).

Built as one PR (#305), in this order. Tests are in `src/bridge/reexec.rs` and
`src/bridge/wake.rs` (unit), `tests/bridge_reexec.rs` (the real binary switching),
`tests/bridge.rs` (wake listeners against fake and in-process servers) and
`tests/http_v1.rs`.

## 1. Detect, hand over, exec

- [x] `examine`: launch path from `argv[0]` and `PATH`, real path, inode and mtime;
      `MIN_AGE`, `--version` probe with `VERSION_TIMEOUT`; `POLL`, `COOLDOWN`,
      `AXL_BRIDGE_AUTO_REEXEC=off`.
- [x] `StdioTransport`: own stdin reader that can pause, track in-flight requests and replies,
      and hand a partial line over.
- [x] `Resume` file (0600, `format` 1, pid-checked, read once) and `Start::detect`;
      `Config::apply_resume`; replayed `initialize`; `tools/list_changed`.
- [x] Tests: `a_changed_file_is_judged_by_age_and_version`,
      `rewriting_in_place_changes_the_snapshot`, `probe_runs_version_with_a_timeout` (fake
      binaries through `fake_bin`), `launch_path_follows_path_like_the_harness`,
      `resume_file_round_trips_once_and_privately`,
      `resume_file_for_another_pid_or_format_is_refused`,
      `requests_are_in_flight_until_answered_or_cancelled`,
      `lines_that_are_not_messages_are_skipped_or_refused`; `tests/bridge_reexec.rs` (a real
      switch mid-session).
- [x] Docs: `cli.md` (the bridge switches in place), `configuration.md`, `architecture.md`.

## 2. Gate wakes and resets during a switch

- [x] `Busy`: `admit` with `BusyGuard`, `begin_switch` / `end_switch`, `deferred` carried in
      the resume file, `reading` and `wait_readers`; the read loop stops on
      `switch_started` (a `biased` select).
- [x] A late cancellation's cleanup holds a guard (`Busy::hold`); the last look counts it.
- [x] Tests: `a_wake_in_delivery_holds_off_the_switch`,
      `a_wake_arriving_during_the_switch_is_kept_for_the_next_process`,
      `listeners_stop_reading_when_a_switch_starts`,
      `a_late_cancellations_cleanup_holds_off_a_switch`.

## 3. Carry the wake lanes' book and the chats

- [x] `WakeBook` (`settled_cleanup`, `cancelled`) per session, `track_wakes`,
      `restore_wake_books`; resumed chats keep their idle age.
- [x] Tests: `a_switch_keeps_what_the_lanes_remember`, `a_switch_keeps_idle_chats_idle`.

## 4. Replay the switch gap

- [x] Store: `outbox_since` (session, kinds, since, after_seq, limit), both backends, metered
      and pausing delegates.
- [x] `/v1/events`: session from `X-Axl-Session` or `?session=`; replay paged until the outbox
      has no more, then `ReplayDone`; live duplicates skipped by id.
- [x] Bridge: `seen` ids (`SEEN_KEEP`), replay asked until `ReplayDone`.
- [x] Tests: `resumed_bridge_replays_wakes_published_in_the_gap` (store matrix),
      `a_long_replay_is_paged_and_then_marked_done` (1200 events over three pages, then a live
      one), `a_replay_cut_off_midway_is_asked_for_again`,
      `a_stopped_listener_replays_once_per_session_and_skips_what_it_saw`.

## 5. Session id out of URLs; old servers

- [x] The bridge and `axl watch` name the session only in `X-Axl-Session`
      (`receiver::open_events`).
- [x] An old server's `missing field `session`` 400: one warning, no more subscribing
      (`events_too_old`); `axl watch` fails with the same error; any other 400 unchanged.
- [x] Tests: `an_old_servers_missing_session_rejection_is_recognised` (store matrix),
      `a_server_older_than_the_session_header_is_asked_once_then_left_alone`,
      `another_bad_request_is_retried_without_the_replay`,
      `a_watch_stream_asks_for_a_server_upgrade_from_an_old_server`.
- [x] Docs: `http-api.md` (header, old servers: upgrade the server first).

## 6. Server-clock positions

- [x] `/v1/events`: `Cursor` at open and every 30 s, only when `EventBus::settled` and nothing
      waits to be sent; `replay_from` from that position less `CURSOR_SLACK`; `ReplayGone`
      past `AXL_OUTBOX_RETENTION_DAYS`; `replay_ms` kept for a client with no position.
- [x] `EventBus`: publishes counted in flight from before the time is read to the broadcast.
- [x] Bridge: `Busy::cursor`, `Replay::{From, Window}`, `WakeBook.cursor`; `ReplayGone` marks
      the replay done and logs the loss.
- [x] Tests: `a_slow_replay_request_still_gets_the_whole_gap` (TestClock, request 5 s late),
      `a_slow_outbox_write_is_never_stamped_before_a_position` (PausingStore holds the write
      past the allowance), `a_position_past_retention_is_reported_gone`,
      `a_gone_replay_is_not_asked_for_again`,
      `a_known_position_is_replayed_from_and_carried_across_the_switch`.
- [x] Docs: `http-api.md` (`Cursor`, `replay_from`, `ReplayGone`), `cli.md`.

## Follow-ups (not in #305)

- [ ] axl-7d2e6c8f: durable reconcile after resume (`POST /v1/wake/pending`; task, autonomy
      and reset durability).
- [ ] axl-86a14939: the remaining `?session=` URLs (client API and hook).
- [ ] axl-e7238521.
