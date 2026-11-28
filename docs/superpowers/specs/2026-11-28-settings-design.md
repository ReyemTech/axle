# Settings: user defaults with per-project overrides

Approved plan: Axle task `01a2234b-2da0-718c-852f-22e0fee1bb9d`. This spec covers the whole
feature; step 1 (the store, the API, `settings_get` and the UI page with the four `ui.*`
keys) is built by `docs/superpowers/plans/2026-11-28-settings.md`.

## Model

- **Three layers.** A built-in default per key, the owner's defaults (scope `user`), and
  per-project overrides (scope = the project). A project override wins over the owner's
  default, which wins over the built-in default.
- **Typed keys.** `src/settings.rs` registers every key with one type, a validator, a
  built-in default, a label and help text, whether a project may override it, and whether
  this release enforces it. Unknown keys and invalid values are refused on write. On read,
  a row with an unknown key or a value the registry no longer accepts is ignored, so a
  tightened validator never breaks a page.
- **Read for agents, write for the human.** Agents read through `settings_get(project?)`,
  the `settings` field of `whoami` and `GET /v1/settings?project=`. The only writer is the
  web UI, behind its sign-in and CSRF check, recorded as `human`.

## Keys

| Key | Type | Default | Per project | Enforced in step |
|---|---|---|---|---|
| `ui.default_view` | `{page: board\|needs-you\|inbox\|tasks, layout: full\|compact, project: "all"\|key}` | board, full, all | no | 1 |
| `ui.theme` | light \| dark \| system | system | no | 1 |
| `ui.board_column_cap` | 4–50 | 12 | yes | 1 |
| `ui.usage_display` | `{show: tokens\|cost\|both, currency: USD}` | both, USD | yes | 1 |
| `review.max_rounds` | 1–20 | 5 | yes | 3 |
| `review.blocking_severity` | P1 \| P2 \| P3 | P2 | yes | 3 |
| `delivery.allow_ui_merge` | bool | false | yes | 4 |
| `work.auto_start_peer_requests` | bool | false | yes | 2 |
| `work.quiet_hours` | `{ranges: [{start, end}] (HH:MM, at most 8, start ≠ end), human_mail_only: bool}` | none | yes | 2 |
| `work.require_plan_default` | bool | false | yes | 2 |
| `work.max_parallel_builds` | 1–16 | 3 | yes | advisory |
| `done.auto_ack_days` | 0–90 | 7 | yes | 2 |
| `needs_you.min_importance` | normal \| high \| urgent | high | yes | 2 |

Decisions made while building step 1:

- `ui.default_view` and `ui.theme` are owner-only: where `/ui` lands and the page theme are
  not about one project. A project tab shows them as "Set in your defaults only".
- `layout: full` is the board's existing "Detailed" density. The density cookie, once the
  viewer picks one, still wins over the setting.
- `page: tasks` opens History (the list of tasks), `needs-you` opens the Overview's Needs you
  strip. The landing project is a key; if it no longer exists `/ui` opens all projects.
- `currency` accepts only `USD`: the price table is in dollars and the server has no
  exchange rates. The field exists so a later release can add currencies without a
  migration.
- The theme is applied as `data-theme` on `<html>`; the dark tokens apply for `dark`, or
  for `system` when the browser prefers dark.

## Storage

`settings (scope, key, value, updated_at, updated_by)`, primary key `(scope, key)`; `scope`
is `user` or the project's **id** (a project's key changes when its folder is adopted; its id
does not). `value` is JSON (`jsonb` on Postgres, JSON-checked text on SQLite).

`setting_events (seq, scope, key, value, previous, at, actor)` is append-only: every set and
reset appends one row with the previous value (`value` null is a reset). Writing the stored
value again, or resetting a key the scope does not set, writes nothing.

Both stores implement `list_settings`, `put_setting` and `setting_events` with the same
behaviour. A project scope resolves a folded project to its survivor inside the write
transaction; on Postgres the write takes `MERGE_LOCK` shared first and then a settings
advisory lock so the recorded previous value is exact. Times come from the caller's clock.

**Folds.** When an adoption merges project A into B, A's rows move to B for keys B does not
set; where both set a key, B's value wins and A's is dropped. Each move is logged with actor
`merge` (cleared on A, set on B).

## Surfaces

- **UI:** `/ui/settings` with a "Your defaults" tab and one tab per project. Each row shows
  the value in words, its source in words ("Built-in default", "Your default", "Inherited
  from your defaults", "Overridden for this project"), a form for its type, and "Reset to
  inherit" when the tab sets it. Keys not enforced yet say "takes effect in a later release".
  Changes apply on the next request.
- **`/ui`** redirects to the default view. Sign-in now lands on `/ui` too.
- **MCP:** `settings_get(project?)` (key or display name; default the caller's project) and
  `whoami.settings`, both `{key: {value, source, enforced}}` with every key present.
- **HTTP:** `GET /v1/settings?project=<key>`, bearer token, same object; 404 for an unknown
  project. No write route.

## Later steps

2. Wire `work.*`, `done.*` and `needs_you.*` to existing code (`work.auto_start_peer_requests`
   replaces and migrates the per-project wake setting; `done.auto_ack_days` replaces
   `AXL_DONE_AUTO_ACK_DAYS`).
3. `review.*`, with the delivery poller.
4. `delivery.allow_ui_merge` and the Merge button.

Also later: the install instructions rule to read settings at session start, and the
settings in the SessionStart resume block.

## Not included

Multi-user and per-person settings; secrets in settings.
