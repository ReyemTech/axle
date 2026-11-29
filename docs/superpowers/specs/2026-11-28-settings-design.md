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
| `work.stall_minutes` | 5–240 | 30 | yes | delegation tracking (stored and shown from 2) |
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

2. **Done.** Wire `work.*`, `done.*` and `needs_you.*` to existing code
   (`work.auto_start_peer_requests` replaces and migrates the per-project wake setting;
   `done.auto_ack_days` replaces `AXL_DONE_AUTO_ACK_DAYS`). Decisions made while building it:
   - **Auto-start migration.** `202611281200_auto_start_to_settings` copies every live
     project's `project_wake_settings.auto_start`, on or off, into `settings` as a project
     override (actor `migration`, logged in `setting_events` at the wake row's `updated_at`),
     so each project keeps the behaviour it had even if the owner's default says otherwise.
     A folded project's row is skipped (it was never read), and a project that already set the
     key on the Settings page keeps that value. The column is then dropped: nothing reads it,
     and a server older than the migration refuses the database anyway (sqlx rejects an
     unknown applied migration). The Projects page's **Wake-ups** panel now shows the value
     read-only with a link to the Settings row; its toggle route and the "Auto-start turned
     on" inbox note are gone (the settings change log records each change).
   - **Quiet hours** are read in the server's local time zone (the C library's `localtime_r`,
     so `TZ` and daylight saving apply), through `Clock::local_offset`, which tests set. A
     range includes its start and excludes its end; `end < start` wraps past midnight. Inside
     a range every wake for the project is held and logged `skipped` with "quiet hours": the
     task's project for routing and owner wakes, the agent's home project (the owner's
     defaults without one) for an inbox wake. Held routing marks the task `queued`; the
     ticker passes over quiet projects without logging and places the queue once the hours
     end. `human_mail_only` lets through the wakes the human causes directly: `human_post`,
     `human_reply`, `human_decision`, `start_now` and `request_approved`. An auto-started
     peer request is not the human's, so it queues.
   - **Plan default** applies to every task created without an explicit `requires_plan`:
     `task_create` and subtasks, `task_request`, promoted messages. `NewTask.requires_plan`
     is `Option<bool>` and the service resolves `None` from the task's project. The UI's New
     task form always sends its **Plan first** box (ticked by default), so it is explicit.
   - **Auto-ack** goes by each task's own project, also on the all-projects board and in
     History: the store takes the owner's cutoff plus per-project cutoffs
     (`TaskFilter::done_since_by_project`, bound as one JSON object) from one read of every
     settings row (`Store::all_settings`). 0 means never (the cutoff is the epoch).
     `AXL_DONE_AUTO_ACK_DAYS`, when set, becomes the built-in default (capped at 90) and logs a
     deprecation line at start.
   - **Needs you threshold** is by the message's project (the owner's default for mail with
     no project, a folded project by its survivor's). The store applies each project's
     threshold inside the query, before the page limit (`human_attention(limit,
     &AttentionThresholds)`, bound as one JSON object like the done cutoffs), so old mail
     below one project's threshold cannot push newer qualifying mail off the page. A question
     with quick replies still shows whatever its importance.
   - **`work.stall_minutes`** (5–240, default 30) is stored and shown now, not enforced:
     delegation tracking will act on it.
3. **Done.** `review.*`, with the delivery poller. Both keys are `enforced: true`: the
   server counts and shows, the agents act through the installed rules. Decisions made
   while building it:
   - **A round** is one comment on the PR's conversation (`GET /issues/{n}/comments`, a new
     poller read per open linked PR, every page) with a line that starts with
     `@codex review` (any case, not followed by a word character). Bots (`[bot]` logins) do
     not count: Codex quotes the words in its own help text. The count is recomputed from
     each read and stored as `task_prs.review_rounds`, which never goes down
     (`MAX`/`GREATEST`); a relink re-inserts the row, so a new PR starts from zero.
   - **Review cap reached** is derived on each read of Needs you, not stored: an open task
     whose open PR has `review_rounds >= review.max_rounds` of the task's project
     (`Store::reviewed_open_prs` lists the candidates). So it shows once per PR, needs no
     dismissal, and goes away when the setting is raised above the count, the PR closes or
     merges, or the task ends. It is not limited to `delivering` tasks: reviews happen while
     the task is still claimed. No thread note is posted at the cap; the agents' rule is to
     stop and tell the human.
   - **Findings** are review comments that start a thread (`in_reply_to_id` null) and carry
     Codex's badge (`![P1 Badge](…)` or a `badge/P1-` shield URL; P0 to P3, the first one
     wins), recorded in `review_findings` (by task, repo and PR number, so a relinked task
     shows only its current PR's) with a title taken from the first line without the badge,
     HTML and bold markers. Any author's badge counts. A recorded finding is never
     rewritten.
   - **Open** means not settled. GitHub's REST API does not expose thread resolution, so a
     finding is **answered** once someone other than its author replies in its thread (the
     install rules have agents reply with the fixing commit), and **outdated** once a read
     shows it with `line` null and `original_line` set. Only open findings move.
   - **Ruling: findings settle only from complete data** (Codex review on #39). The review
     comment list is read newest first only back to `review_comment_cursor`, so it is a
     partial snapshot (more than 100 comments, or a cursor advanced before step 3) and is
     never used to judge a finding it leaves out. Each stored open finding is read again by
     id (`GET /pulls/comments/{id}`, `WorkKind::Finding`), at most five per PR per cycle, in
     a round-robin by comment id that resumes after the last finding read
     (`PollState::finding_cursor`, kept while the PR has open findings), so ten open
     findings are all read within two cycles whatever the clock says (Codex re-review on
     #39: refresh times pruned with the planned batch starved all but the first five), under the cycle's request cap and always unconditional
     (no ETag is kept). Its fresh copy settles it as outdated when it has no line; a `404`
     settles it as outdated (deleted) only when the repo answered another request that
     cycle, so lost access never settles anything (and a `404` here never marks the repo
     unreachable). Answered still comes from replies, which are new comments the cursor read
     always sees. The settle write re-reads the PR row so it never rolls back the review
     state or cursors written in the same cycle.
   - **Blocking** is `severity <= review.blocking_severity` (P0 is most severe and always
     blocks; the setting stays P1 to P3). The task page lists open findings as Blocking and
     Not blocking and counts the settled ones; the status line adds "N of M review rounds"
     or "review cap reached".
   - **Ruling: no server-side subtasks.** The server never files follow-up subtasks for
     findings below the cutoff; that stays an agent rule in `src/install/instructions.md`.
   - **Instructions.** The install rules now say to read the settings at session start
     (`whoami.settings` or `settings_get`), to respect `review.max_rounds`,
     `review.blocking_severity` and `work.max_parallel_builds`, and to post `task_post`
     milestones only at start, branch push or PR open, blocked and done (a delegation-plan
     rule, carried here so one change edits the file).
4. **Done.** `delivery.allow_ui_merge` and the **Merge PR** button; the key is
   `enforced: true`. Decisions made while building it:
   - **A separate merge credential.** `TokenPurpose::Merge` joins `Read`; production uses
     `PurposeTokens { read: AXL_GITHUB_TOKEN, merge: AXL_GITHUB_MERGE_TOKEN }`, so the read
     token stays read-only and the poller can never obtain the write one. "A write-capable
     credential exists" means the provider returns a merge token for the repo; whether it
     really can merge is learned from GitHub's answer (a `403` says so). The merge needs the
     read token too (`AppState::merger` exists only with both): the PR is read again first.
   - **Ready** (`service::delivery::merge::not_ready`, from what the poller stored): open,
     read by GitHub, CI `passing` (no CI is not green), `mergeable_state` `clean` (which
     already excludes drafts, conflicts, branch-rule blocks, `behind` and `unstable`), and
     no open finding with `severity.blocks(review.blocking_severity)`. Each failed condition
     is one sentence under the disabled button.
   - **Shown** only when the project's setting is on, the merge credential exists, and the
     task is open with an open GitHub PR; otherwise the button is absent (not disabled).
   - **The click re-checks everything** in `DeliveryService::merge_from_ui`: task open,
     setting, credential, stored readiness, then a fresh `GET /pulls/{n}` (open, not merged,
     not a draft, `clean`, head equal to the stored head whose CI was read; a different head
     is refused as stale without sending anything), then `GET /repos/{o}/{r}` for the
     allowed methods (merge commit, then squash, then rebase; none is a refusal), then
     `PUT /pulls/{n}/merge` with `sha` set to that head. `405`, `409`, `422`, `403` and `404`
     map to our own sentences with what to do; GitHub's message is never shown.
   - **Ruling: merge methods are read with the merge token, never guessed** (Codex review on
     #45). GitHub may leave `allow_merge_commit`, `allow_squash_merge` and
     `allow_rebase_merge` out of `GET /repos/{o}/{r}` for a read-only token, so that read
     uses the merge credential (`GithubClient::get_fresh_for_merge`). The fields are
     `Option<bool>`: a method GitHub says is off is never tried; the ones it allows or leaves
     out are tried in order (merge commit, squash, rebase, at most three PUTs), moving to the
     next only on a `405` whose message says the method is not allowed
     (`MergeRefused::MethodNotAllowed`; the message is read for that and never shown). Any
     other refusal stops at once, and all three refused is its own sentence
     (`MergeError::AllMethodsRefused`).
   - **Recorded:** a `merged_from_ui` task event (actor human; payload number, head SHA,
     method, merge commit) and a normal-importance system note in the thread. The Merged
     stage is still the poller's: the action nudges the repo and the poller applies the
     merge as for any other, so there is one path to Merged.
   - **Owner only** means the signed-in UI session; the POST goes through the UI's session
     and CSRF checks like every other action. No store change was needed (the event and note
     use `append_task_event` and `insert_message`).

Also later: the settings in the SessionStart resume block.

## Not included

Multi-user and per-person settings; secrets in settings.
