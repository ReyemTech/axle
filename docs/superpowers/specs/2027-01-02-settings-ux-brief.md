# Settings UX brief: global and per-project customizations

Task `axl-565aa983` (React UI 9b, Settings overhaul). The owner's words: "settings screen also
need a full overhaul... it's a mess to do it now.. specially per project customizations".

This brief audits today's Settings and states the job of the new screen. Round 2 records the
owner's answers, moves the per-project editors into Settings, and regroups the 94 keys by
the job the owner is doing. The mockups are in
`docs/superpowers/mockups/settings/`. They follow the approved identity (PR #960): the
`overlay` elevation, icons beside words, 4px controls, and The State-Driven Actions Rule.

## What is there

- **Keys:** `src/settings.rs` registers **94 keys**.
  - **79** may be overridden per project; **15** are global only (`per_project: false`).
  - **42** are gated: a config file's change to one waits for the owner.
  - **8** may never come from a file.
  - **1** is stored but not yet enforced.
- **Sections:** `SECTIONS` in `src/ui/settings.rs` has **10**, by key prefix (`section_of`):

  | Section | Keys |
  |---|---|
  | Work and wake-ups | 27 |
  | Delivery | 22 |
  | Review | 12 |
  | Autonomy | 10 |
  | Interface | 5 |
  | Handoff | 5 |
  | Needs you | 4 |
  | Knowledge | 4 |
  | Agent context | 4 |
  | Done | 1 |

  The module comment still says 8 sections.
- **Layers**, lowest to highest (`settings::Source`, `docs/configuration.md`):
  1. the built-in default;
  2. the workspace repo's `axle.toml`;
  3. your defaults (the Settings page, all projects);
  4. the project repo's `.axle/config.toml`;
  5. the project's overrides (the Settings page).

  A key locked in `axle.toml` pins the workspace value, and every higher layer is ignored.
  A file that fails any check is refused whole, and the last good one stays in force.
- **One page**, `/ui/settings`:
  - **Scope:** the page edits one scope at a time, your defaults or one project. The scope
    comes from the **top bar's** project picker (or `?scope=`). The page says "Editing: X ·
    change scope in the top bar".
  - **Rows:** each row renders its full editor inline: checkbox, select, number, time, text,
    the list editor, a multi-picker, View JSON, What this covers, Test a path.
  - **Saving:** a row saves on change, and a toast offers Undo. Without script, a section
    posts with one Save button.
  - **Reset:** a row resets to inherit with a link.
  - **Source words:** each row names its source: "Built-in default", "Your default",
    "Inherited from your defaults", "Overridden for this project", "Set by the workspace
    repo's axle.toml @ abc1234", "Set by this project's .axle/config.toml @ abc1234",
    "Set in your defaults only".
  - **Overrides:** on your defaults, a row lists "Overridden in: a, b" with links.
- **Pending decisions:** a gated key's file change shows inside its row as "Waiting for you:
  … changes this from X to Y", with Approve change and Reject change. Lock-list changes,
  refused files and registry changes show in a separate **Config files** block at the top.
- **Per-project customization elsewhere:**
  - **Project page:** standing jobs, task sources, signal hook, autonomy panel, rename,
    hide, move.
  - **Other pages:** Agent context (`/ui/settings/context`), Config repo
    (`/ui/settings/config-repo`) and Agent profiles (`/ui/capabilities`).
  - The Settings page links the last three as loose lines above the search.

## What makes it a mess

1. **The scope is chosen away from the page.** The project you edit follows the top bar's
   picker, a global control that also filters the board. The Settings page only shows
   "Editing: X" as one line. So it is easy to change your defaults while meaning one project,
   or the reverse, and the save is instant.
2. **Per-project overrides cannot be seen as a set.** A project's overrides are scattered
   among 79 rows, each marked only by an "Overridden" chip. There is no "only overridden"
   filter and no count, and the row does not show the value you would go back to. There is
   also no view across projects: "Overridden in: a, b" appears row by row, on your defaults
   only. So cleaning up, comparing or resetting a project means scrolling and clicking row by
   row.
3. **Where a value comes from takes reading.** Five layers, a lock and a pending change are
   told in seven different sentences. An override sitting over a repo file reads the same as
   one over a default. What inherits a change is never said before you save.
4. **Every editor is always open.** 94 rows with live selects, textareas, JSON and tests make
   a page of about 10,000px. An accidental change saves at once, and a scroll wheel over a
   select or number field can change it. A row costs about 90 to 120px, so about 8 rows fit on
   a screen.
5. **Project customization lives in five places.** They are Settings (project scope), the
   Project page, Agent context, Config repo and Agent profiles, with different controls and
   save models. Pending file changes sit both in rows and in a Config files block.

## Job of the screen

Let the owner answer, in seconds and without leaving the page:
- What is this setting, for all projects or for one?
- Where does the value come from?
- What would change, and for whom, if I edit it?

Then let them change it with as few clicks as today, clean up a project's overrides, and
decide waiting file changes.

**Density target:** at least today's rows per screen. The mockups reach about **16 rows per
1080px screen** against about 8 today, because the editors move out of the rows.

## Decided (round 2, 2027-01-02)

- **A. Label:** the layer set on this page for every project is called **All projects**
  everywhere: source labels, legends, the scope switcher, modals and the overrides table.
  It replaces "your defaults" and "Server".
- **B. Editing:**
  - **Inline** for a key with one simple field (a switch, a short choice, a number). It
    saves on change, and a toast says what changed, with **Undo**. This is today's click
    count, so the common edit costs no extra click.
  - **The Edit… modal** for a complex value (lists, JSON, schedules, text, risk tiers, or a
    record such as a standing job). Inline rows also have Edit…, for the preview or a scope
    choice.
  - The modal's title is the verb ("Change blocking severity"). It holds the scope it
    applies to, the value editor (Select, Switch or Input, no native widgets), and a preview
    of the effect naming who inherits it and who does not, and why. Then **Save change**.
- **C.** The per-project editors move into Settings, in the project scope. See "What moves
  into Settings".
- **Taxonomy:** the sections are regrouped by the owner's job. See "Section taxonomy".

## Decided (round 3, 2027-01-02)

- **Fleet** stays a group of its own.
- **Release and deploy** gets All projects defaults that new projects start from, with
  per-project overrides like every other section. See "Release and deploy: All projects
  scope".
- **Project names** keep the `org › repo` form, as drawn (`Project::label`).

## Scope and source model

- **Scope switcher** in the page's head card (the ProjectPicker): **All projects** or one
  project. It is local to the page; the top bar's scope only sets where it starts.
- **Source label in words** on every row:

  | Label | Layer | Shown in |
  |---|---|---|
  | **Default** | The built-in default | Both scopes |
  | **Config repo @abc1234** | The workspace `axle.toml` | Both scopes |
  | **All projects** | Set on this page for every project | Both scopes |
  | **Project repo @abc1234** | That project's `.axle/config.toml` | Project scope |
  | **Overridden here** | This project's own value, with "inherits <value> from <source>" beside it | Project scope |
  | **Overridden in <project> +N** | On an All projects row: which projects override it | All projects |
  | **Locked by config repo @abc1234** | A lock in `axle.toml` | Both scopes |
  | **All projects only** | A key a project cannot override, seen from a project | Project scope |
  | **Set here** | A record that exists only in this project (a standing job, a task source) | Project scope |

- **Project scope:**
  - an **All 79 / Only overridden (N)** filter;
  - **Reset all overrides…** under More actions, a confirm that lists them.
- **Overrides across projects:** one table.
  - Rows are the keys any project overrides; columns are All projects plus each project.
  - A cell reads "inherits" or shows the project's value.
  - There is a reset per cell, per project and per key.
- **Pending decisions:**
  - The row shows a **Waiting for you** chip and "Config repo @c41d7a0 changes this from P2
    to P1".
  - The head card's primary action becomes **Review changes (N)…**, and its modal decides
    the change.
  - Refused files and lock changes join the same list.
- **Search** matches labels, keys and meanings across every group. Results keep their group
  and section heads, so a hit says where it lives.

## What moves into Settings (C)

| Today | Where | Decision | Why |
|---|---|---|---|
| Task sources (GitHub Issues intake: repository, label or Projects v2 status, enabled) | Project page | **Moves** to Intake and planning › Task sources | A per-project rule for how work arrives, next to `delivery.triage_unlinked_prs`, which does the same for pull requests |
| Standing jobs (name, instructions, pinned agent, attached sources, enabled) | Project page › Standing jobs | **Moves** to Intake and planning › Standing jobs and schedules | `work.schedules` and `work.triggers` already name jobs, so one section shows what runs, when and for whom |
| Delivery stages, release source, tag prefix, deploy source, required environment | Project page › Delivery | **Moves** to Delivery › Release and deploy, as **five new setting keys** with All projects defaults (round 3) | Per-project delivery configuration, with its own Save button today; the same kind of thing as the merge settings |
| Signal webhook (signing secret, URLs, rotate, delete) | Project page › Webhook | **Moves** to Delivery › Release and deploy, as one row with **Rotate secret…** and **Delete…** modals; Intake's triggers row links to it | It is configuration. The secret shows once, in the Rotate modal, as today |
| Agent instructions | Already in Settings (`agent.instructions`) | **Stays** in Agents › Agent context, now edited in a modal | Already a setting; the modal adds the preview |
| The project's overrides list | Project page › Overrides | **Replaced** by a link to Settings for this project, Only overridden | The same data, shown once |
| Recent signals log | Project page | **Stays**, linked from Release and deploy | Activity, not configuration |
| Autonomy panel (held or running, limit readings) and Wake-ups status | Project page | **Stays**, linked from Agents › Autonomy and wake-ups | Live state, not configuration; the autonomy keys are already settings |
| Knowledge findings and docs | Project page | **Stays** | Content agents write, not configuration |
| Rename, hide, move, adopt a remote | Project page | **Stays** | The project's identity and admin |
| Agent context preview (composed bundle, session previews) | `/ui/settings/context` | **Stays**, linked as **Preview what agents receive…** from Agent context | A read-only diagnostic view, too large for a modal |
| Skills, sources and plugins, with their review cards | `/ui/settings/context` | **Stays**, linked | Many records, each with approvals and diffs; a screen of its own |
| Config repo binding and sync status | `/ui/settings/config-repo` | **Stays**, linked from All projects › More actions | Workspace administration, not a preference. The Edit modal of a key a file sets adds **Propose in config repo…**, which uses that page's existing PR flow |
| Agent profiles | `/ui/capabilities` | **Stays**, linked from the Agents group | Per agent, not per project |

## Section taxonomy

The nav shows **6 groups**, each listing its sections:

| Group | Section | Keys | Moved editors (project scope) |
|---|---|---|---|
| Workspace | Interface | 6 | |
| Workspace | Needs you | 4 | |
| Workspace | Knowledge search | 4 | |
| Intake and planning | New work | 4 | |
| Intake and planning | Task sources | 1 | GitHub Issues intake |
| Intake and planning | Standing jobs and schedules | 2 | Standing jobs |
| Intake and planning | Plans | 5 | |
| Agents | Capacity and limits | 5 | |
| Agents | Autonomy and wake-ups | 6 | |
| Agents | Stalls and hand-overs | 5 | |
| Agents | Sessions and handoff | 6 | |
| Agents | Agent context | 4 | |
| Fleet | Placement | 4 | |
| Fleet | Runs and retention | 5 | |
| Review | Review rounds | 7 | |
| Review | Quality gates | 7 | |
| Delivery | Pull requests and stacks | 4 | |
| Delivery | Merging | 6 | |
| Delivery | Merge safety | 5 | |
| Delivery | Engine and GitHub | 4 | |
| Delivery | Release and deploy | 5 (new) | Signal webhook (per project only) |

- **Sections:** 21. The largest hold **7** keys (Review rounds and Quality gates), where
  before the largest held 27 and 22.
- **Groups:** Workspace 14, Intake and planning 12, Agents 26, Fleet 9, Review 14,
  Delivery 24 (19 today plus the five new Release and deploy keys; 99 keys after task 9b,
  84 of them per project). Agents is the largest group, but each of its five sections holds 4 to 6
  keys.

Why these cuts:
- **Work and wake-ups (27)** held four jobs:
  - how work arrives: New work, and Standing jobs and schedules;
  - how much runs at once: Capacity and limits;
  - what happens when a holder goes quiet: Stalls and hand-overs;
  - fleet runs: Fleet.
- **Autonomy (10)** mixed its pacing with money and limits. The limits join the build cap
  in Capacity and limits, and plan auto-approval joins Plans.
- **Delivery (22)** splits by what the owner decides:
  - how PRs and stacks move;
  - when Axle merges;
  - how safe a merge must be;
  - how the engine talks to GitHub.

  The two PR checklist keys are review gates, so they join Quality gates.
- **Done (1)** was a section of one key. It joins Interface, because it is about what the
  board shows.

### Old to new

| Old section (keys) | New sections (keys) |
|---|---|
| Work and wake-ups (27) | Agents › Stalls and hand-overs (5); Fleet › Runs and retention (5); Intake and planning › New work (4); Fleet › Placement (4); Intake and planning › Plans (3); Intake and planning › Standing jobs and schedules (2); Agents › Capacity and limits (2); Agents › Autonomy and wake-ups (1); Agents › Sessions and handoff (1) |
| Delivery (22) | Delivery › Merging (6); Delivery › Merge safety (5); Delivery › Pull requests and stacks (4); Delivery › Engine and GitHub (4); Review › Quality gates (2); Intake and planning › Task sources (1) |
| Review (12) | Review › Review rounds (7); Review › Quality gates (5) |
| Autonomy (10) | Agents › Autonomy and wake-ups (5); Agents › Capacity and limits (3); Intake and planning › Plans (2) |
| Interface (5) | Workspace › Interface (5) |
| Handoff (5) | Agents › Sessions and handoff (5) |
| Needs you (4) | Workspace › Needs you (4) |
| Knowledge (4) | Workspace › Knowledge search (4) |
| Agent context (4) | Agents › Agent context (4) |
| Done (1) | Workspace › Interface (1) |

### Renames, merges and removals

**No key renames.** Keys are an API: `axle.toml`, `.axle/config.toml`, `settings_get` and
the agents' memories all name them. The taxonomy is UI only: `section_of` becomes a table
from key to group and section.

Proposed instead:
- **`work.schedules` is marked `enforced: false`**, the one stored-but-not-enforced key. But
  `src/service/schedules.rs` runs schedules, `docs/configuration.md` documents them as
  working, and standing jobs read them. So Settings wrongly says "Stored now; takes effect
  in a later release". Verify this, then set `enforced: true`.
- **Merge `handoff.on_context` into `handoff.context_percent`.** It becomes one "Hand off
  at" control: Off, or a percent. A switch plus a threshold are two rows for one decision.
  Keep the old key readable and write both, as a migration would.
- **Show `delivery.auto_merge_paused` as a page action, not a row.** It is an emergency stop
  for all projects, like the Wake-ups pause. It becomes **Pause auto-merge…** in the
  Delivery group's head, and shows on the top bar while paused. The key stays.
- **Label changes only:**
  - "Guardrail checks" becomes "When axl check is missing", which says what it governs.
  - "Stall after" becomes "Show as stalled after".
  - "Autonomy API budget, all projects" keeps its label and shows only in the All projects
    scope.
- **Nothing to remove.** Every key has a reader.

## Every key

All 94 keys, with their current section, new place, scope and meaning. Each meaning is the
first clause of the key's registered help.

| Key | Label | Current section | New section (group › section) | Scope | Meaning |
|---|---|---|---|---|---|
| `ui.default_view` | Default view | Interface | Workspace › Interface | all projects only | Where /ui lands, the board's card layout when you have not picked one, and which project it opens on. |
| `ui.theme` | Theme | Interface | Workspace › Interface | all projects only | Light, dark, or follow the system setting. |
| `ui.board_column_cap` | Board column cap | Interface | Workspace › Interface | per project | Cards each board column shows before "Show N more". |
| `ui.board_delivery_layout` | Board delivery layout | Interface | Workspace › Interface | per project | Work in delivery on the board: one Shipping column between Review and Done, each card tagged with what it… |
| `ui.usage_display` | Usage display | Interface | Workspace › Interface | per project | What a task's usage line shows: tokens, API-equivalent cost, or both. |
| `done.auto_ack_days` | Auto-ack done after | Done | Workspace › Interface | per project | Days before finished work leaves the Done column on its own |
| `needs_you.min_importance` | Needs you threshold | Needs you | Workspace › Needs you | per project | The least important mail that shows in Needs you. |
| `needs_you.escalate_after_hours` | Agent problems show after | Needs you | Workspace › Needs you | per project | Hours an agent-side problem lasts before Needs you shows it |
| `needs_you.conflict_after_hours` | PR conflicts and overlaps after | Needs you | Workspace › Needs you | per project | Hours a pull request may conflict with its base, or two open pull requests may change the same files,… |
| `needs_you.question_stale_days` | Human questions stale after | Needs you | Workspace › Needs you | per project | Show a stale marker after this many days without an answer |
| `knowledge.embeddings_provider` | Knowledge search embeddings | Knowledge | Workspace › Knowledge search | all projects only | Which embeddings service ranks knowledge_list searches by meaning as well as by keyword |
| `knowledge.embeddings_endpoint` | Embeddings endpoint | Knowledge | Workspace › Knowledge search | all projects only | The service's base URL, such as https://openrouter.ai/api or http://tei:8080 |
| `knowledge.embeddings_model` | Embeddings model | Knowledge | Workspace › Knowledge search | all projects only | The model id the service embeds with |
| `knowledge.embeddings_region` | Bedrock region | Knowledge | Workspace › Knowledge search | all projects only | The AWS region Bedrock is called in. |
| `work.auto_start_peer_requests` | Auto-start peer requests | Work and wake-ups | Intake and planning › New work | per project · gated | Work requests from other agents start without waiting for your approval. |
| `work.wake_on_new_task` | Wake agents for new tasks | Work and wake-ups | Intake and planning › New work | per project | A new open task wakes the live sessions of the project's agents that may claim it: the one with the most… |
| `tasks.duplicate_min_score` | Duplicate warning bar | Work and wake-ups | Intake and planning › New work | per project | The lowest score, from 0 to 1, at which task_create and task_request warn of a possible duplicate |
| `work.task_nesting_limit` | Agent task nesting limit | Work and wake-ups | Intake and planning › New work | per project | Maximum child-task nesting depth agents may create |
| `delivery.triage_unlinked_prs` | Triage unlinked PRs | Delivery | Intake and planning › Task sources | per project · gated | Open a "Triage PR #N" task for each open pull request in the project's repo that no task holds, so an… |
| `work.schedules` | Recurring tasks | Work and wake-ups | Intake and planning › Standing jobs and schedules | per project · **marked not enforced** | Tasks this project creates on a schedule, in the server's local time |
| `work.triggers` | Event triggers | Work and wake-ups | Intake and planning › Standing jobs and schedules | per project | Rules that turn an event into a plan-first task in this project |
| `work.require_plan_default` | Plan first by default | Work and wake-ups | Intake and planning › Plans | per project · gated | Tasks agents create without saying otherwise require a plan you approve before work starts |
| `work.planning_model` | Planning model | Work and wake-ups | Intake and planning › Plans | per project | The model a plan you approve is written on, per harness: the agent drafts it in a subagent on this model,… |
| `work.plan_auto_approve` | Automatic plan approval | Autonomy | Intake and planning › Plans | per project · gated | Whether eligible small plans are approved immediately or after an owner veto window |
| `work.plan_low` | Low-risk plan paths | Autonomy | Intake and planning › Plans | per project · gated | Extra path globs that count as low risk for automatic plan approval only, one per line, at most 200 |
| `work.max_parallel_plans` | Parallel plans | Work and wake-ups | Intake and planning › Plans | per project | Most plans one session is drafting and still given a task that needs a plan |
| `work.max_parallel_builds` | Parallel builds | Work and wake-ups | Agents › Capacity and limits | per project | Most builds one session is given at once, and autonomy's busy-session limit per machine. |
| `work.claim_over_limit` | Claiming the next task at the limit | Work and wake-ups | Agents › Capacity and limits | per project | What task_claim with next does when the caller's subscription account is at the limit above: warn or refuse |
| `work.autonomy_limit_percent` | Autonomy stops at | Autonomy | Agents › Capacity and limits | per project · gated | Percent of a subscription account's 5-hour or weekly limit at which autonomy stops waking its sessions… |
| `work.autonomy_daily_budget` | Autonomy API budget | Autonomy | Agents › Capacity and limits | per project · gated | US dollars of API-billed usage this project may spend a day before autonomy stops waking its API-key sessions |
| `work.autonomy_daily_budget_all` | Autonomy API budget, all projects | Autonomy | Agents › Capacity and limits | all projects only · gated | US dollars of API-billed usage all projects together may spend a day before autonomy stops waking any… |
| `work.autonomy` | Autonomy | Autonomy | Agents › Autonomy and wake-ups | per project · gated | Whether Axle keeps this project's agents working on their own: resume wakes an idle agent holding an… |
| `work.autonomy_idle_minutes` | Autonomy idle time | Autonomy | Agents › Autonomy and wake-ups | per project · gated | Minutes an agent must be idle before autonomy nudges it or routes it a task. |
| `work.autonomy_max_nudges` | Autonomy nudges before flagging | Autonomy | Agents › Autonomy and wake-ups | per project · gated | Nudges without progress after which the task shows in Needs you |
| `work.autonomy_reminder_minutes` | Autonomy turn reminder cooldown | Autonomy | Agents › Autonomy and wake-ups | per project | Minimum minutes between end-of-turn reminders for a session. |
| `work.autonomy_busy_minutes` | Autonomy busy silence | Autonomy | Agents › Autonomy and wake-ups | per project | Minutes without tool activity before a busy session gets an informational hint. |
| `work.quiet_hours` | Quiet hours | Work and wake-ups | Agents › Autonomy and wake-ups | per project | Ranges in the server's local time with no wake-ups |
| `work.stall_minutes` | Stall after | Work and wake-ups | Agents › Stalls and hand-overs | per project | Minutes without activity before a subagent or a claimed task shows in Needs you as stalled. |
| `work.stall_release_hours` | Release quiet holders after | Work and wake-ups | Agents › Stalls and hand-overs | per project | Hours a blocked task's holder may go without a tool call before Axle releases the task for another agent |
| `work.fruitless_release_limit` | Park after fruitless releases | Work and wake-ups | Agents › Stalls and hand-overs | per project | Times in a row agents may claim a task and release it with no work in between before Axle moves it to the… |
| `work.share_followups` | Share PR follow-ups | Work and wake-ups | Agents › Stalls and hand-overs | per project | When a task's pull request holds all of its work and its owner has been busy, quiet or offline for the… |
| `work.followup_owner_grace` | Follow-up owner grace | Work and wake-ups | Agents › Stalls and hand-overs | per project | Minutes a task's owner may be busy, quiet or offline before a fix its pull request needs becomes a… |
| `handoff.enabled` | Session handoff | Handoff | Agents › Sessions and handoff | per project | Axle asks a session to write a handoff and continues in a fresh one when its context fills or it finishes… |
| `handoff.context_percent` | Hand off at | Handoff | Agents › Sessions and handoff | per project | How full a session's context is, in percent, before Axle asks for a handoff |
| `handoff.on_context` | Hand off when context fills | Handoff | Agents › Sessions and handoff | per project | Ask for a handoff when the context reaches the threshold above. |
| `handoff.on_task_done` | Hand off after each finished task (needs herdr or tmux) | Handoff | Agents › Sessions and handoff | per project | Ask for a handoff when a session finishes a task and holds no other |
| `handoff.driver` | Reset with | Handoff | Agents › Sessions and handoff | per project | What clears a session in place after its handoff is saved |
| `harness.codex.opening_prompt` | Codex opening prompt | Work and wake-ups | Agents › Sessions and handoff | all projects only | The prompt `axl codex` and fresh SessionStart hooks use to orient Codex and offer available tasks. |
| `agent.instructions` | Agent instructions | Agent context | Agents › Agent context | per project · gated | Text every agent session receives at start and in whoami, after Axle's own rules |
| `sources.trusted_owners` | Trusted source owners | Agent context | Agents › Agent context | all projects only · gated | GitHub owners whose agent context sources may use the auto update policy |
| `registry.official` | Official marketplace | Agent context | Agents › Agent context | all projects only · gated | on: every workspace subscribes to the official marketplace as an agent context source |
| `registry.official_repo` | Official marketplace repository | Agent context | Agents › Agent context | all projects only · gated | The GitHub repository Axle treats as the official marketplace: its entries are labelled official, and the… |
| `fleet.default_harness` | Fleet harness | Work and wake-ups | Fleet › Placement | per project | The harness Run on fleet starts when you do not pick one. |
| `fleet.node` | Fleet node | Work and wake-ups | Fleet › Placement | per project | The node Run on fleet places this project's runs on |
| `fleet.labels` | Fleet labels | Work and wake-ups | Fleet › Placement | per project | Labels a node must carry to run this project's runs, such as arm64 or executor:docker |
| `fleet.auto_dispatch` | Fleet automatic dispatch | Work and wake-ups | Fleet › Placement | per project · gated | When autonomy picks up or chains a task and no idle session can take it, Axle queues a fleet run on the… |
| `fleet.max_runtime_minutes` | Fleet run time limit | Work and wake-ups | Fleet › Runs and retention | per project | Minutes a fleet run may take before Axle stops it as timed out. |
| `fleet.max_retries` | Fleet retries | Work and wake-ups | Fleet › Runs and retention | per project | How often Axle queues a fleet run again after its node went quiet |
| `fleet.unclaimed_alert_minutes` | Unclaimed fleet run alert | Work and wake-ups | Fleet › Runs and retention | per project | Minutes a queued fleet run may wait for a node before Needs you says why. |
| `fleet.keep_workdir_hours` | Keep fleet work folders | Work and wake-ups | Fleet › Runs and retention | all projects only | Hours a node keeps a finished run's clone before deleting it. |
| `fleet.log_retention_days` | Fleet log retention | Work and wake-ups | Fleet › Runs and retention | all projects only | Days Axle keeps fleet run logs. |
| `review.source` | Review source | Review | Review › Review rounds | per project · gated | Where a pull request's review may come from |
| `review.reviewer_login` | Reviewer account | Review | Review › Review rounds | per project · gated | The GitHub account whose review answers a review request and counts as a round |
| `review.request_message` | Review request message | Review | Review › Review rounds | per project · gated | The comment Axle posts on a pull request to ask for a review round, such as @codex review, @coderabbitai… |
| `review.request_as` | Post review requests as | Review | Review › Review rounds | per project · gated | Who posts the review request: app, pat, or none |
| `review.reply_as` | Post review replies as | Review | Review › Review rounds | per project · gated | Who posts replies to review threads: app, pat, or agent |
| `review.first_round_wait` | First round wait | Review | Review › Review rounds | per project · gated | Minutes Axle waits for the reviewer's own first round on a pull request that is ready for review and whose… |
| `review.max_rounds` | Review rounds cap | Review | Review › Review rounds | per project · gated | Most review rounds on one pull request |
| `review.blocking_severity` | Blocking severity | Review | Review › Quality gates | per project · gated | Review findings at this severity or worse must be fixed before merge |
| `review.local` | Review locally before pushing | Review | Review › Quality gates | per project · gated | Agents review their own diff locally before each push of a pull request branch and fix what it finds, when… |
| `review.local_rounds` | Local review rounds | Review | Review › Quality gates | per project · gated | Most local review rounds before a push |
| `review.local_reviewer` | Local reviewer | Review | Review › Quality gates | per project · gated | Who reviews locally: auto uses the other vendor first and falls back to the agent's own |
| `guardrails.enforce` | Guardrail checks | Review | Review › Quality gates | per project · gated | What task_complete does when the task's pushed head has no passing or overridden axl check result: off… |
| `delivery.pr_checklist` | PR verification checklist | Delivery | Review › Quality gates | per project | Keep a verification checklist in each linked pull request's body: specs, guardrails, local review, CI and… |
| `delivery.pr_checklist_items` | PR checklist extra items | Delivery | Review › Quality gates | per project | Your own items for the PR verification checklist, after Axle's: a JSON list of {"id", "text",… |
| `delivery.auto_complete` | Auto-complete tasks | Delivery | Delivery › Pull requests and stacks | per project · gated | Complete a claimed task by itself once its pull request's head has green CI, a review and no unresolved… |
| `delivery.retarget_stacked` | Retarget stacked PRs after merge | Delivery | Delivery › Pull requests and stacks | per project | When a parent PR merges, change an open stacked child to target the parent's base branch if GitHub has not… |
| `delivery.auto_restack` | Restack stacked PRs automatically | Delivery | Delivery › Pull requests and stacks | per project · gated | When a stacked parent PR is force-pushed, rebase each child PR onto the parent's new head with the write… |
| `delivery.register_stacks` | Register stacked PRs as GitHub stacks | Delivery | Delivery › Pull requests and stacks | per project | When an open PR targets another open PR's branch, register the chain down to the default branch as a… |
| `delivery.allow_ui_merge` | Merge from the UI | Delivery | Delivery › Merging | per project · gated | Offer a Merge PR button on the task page |
| `delivery.auto_merge` | Auto-merge | Delivery | Delivery › Merging | per project · gated | Whether Axle merges a pull request by itself once every gate passes: off, shadow or on |
| `delivery.auto_merge_paused` | Pause auto-merge | Delivery | Delivery › Merging | all projects only | Stop auto-merge in every project at once, whatever each project sets: it merges nothing, and each decision… |
| `delivery.merge_queue_attempts` | Merge queue admission attempts | Delivery | Delivery › Merging | per project · gated | How many times auto-merge asks GitHub to admit a PR or stack before showing the refusal in Needs you and… |
| `delivery.auto_merge_release_prs` | Auto-merge release PRs | Delivery | Delivery › Merging | per project · gated | Let auto-merge merge release pull requests too |
| `delivery.approval_max_growth` | Approval growth allowance | Delivery | Delivery › Merging | per project · gated | How much a high-risk pull request you approved may grow, in percent of its changed lines at approval,… |
| `delivery.auto_merge_tiers` | Auto-merge risk tiers | Delivery | Delivery › Merge safety | per project · gated | Which changed paths make a pull request high or low risk |
| `delivery.auto_merge_presets` | Auto-merge presets | Delivery | Delivery › Merge safety | all projects only · gated | Your own auto-merge risk-tier presets, which a project's risk tiers name as custom:name next to the… |
| `delivery.auto_merge_guard` | Auto-merge follow-up guard | Delivery | Delivery › Merge safety | per project · gated | What Axle does when the project's follow-up rate goes above delivery.auto_merge_guard_rate with at least… |
| `delivery.auto_merge_guard_rate` | Follow-up guard threshold | Delivery | Delivery › Merge safety | per project · gated | Follow-ups per 1,000 merges above which the auto-merge follow-up guard acts |
| `delivery.auto_merge_guard_min_merges` | Follow-up guard minimum merges | Delivery | Delivery › Merge safety | per project · gated | The fewest merges in the guard's 30-day window before it judges the rate at all |
| `delivery.engine_rules` | Delivery engine rules | Delivery | Delivery › Engine and GitHub | per project · gated | Whether the delivery engine acts for an embedder's own rule: engine or shadow |
| `delivery.github_budget_percent` | GitHub budget share | Delivery | Delivery › Engine and GitHub | per project | Percent of each GitHub credential's rate budget the delivery engine may spend per rate-limit window,… |
| `delivery.write_credential` | Write credential | Delivery | Delivery › Engine and GitHub | per project · gated | Which GitHub credential writes and merges in this project's repository: app uses the GitHub App when it is… |
| `delivery.pr_labels` | Pull request labels | Delivery | Delivery › Engine and GitHub | per project | Whether Axle labels linked pull requests: shadow or live |

## Release and deploy: All projects scope

Today these live in the `project_delivery` table, one row per project, edited on the
Project page. A project with no row uses `ProjectDelivery::defaults`: no stages, and
GitHub sources for a `github.com` key, generic ones otherwise. Task 9b turns five of its
fields into registered settings, so they take the usual layers: Default, Config repo, All
projects, Project repo, Overridden here.

| New key | Kind | Built-in default | Replaces |
|---|---|---|---|
| `delivery.stages` | A subset of `in_pr`, `merged`, `released`, `deployed`, in stage order | `[]` (no stages: a task is done when its agent completes it) | `project_delivery.stages` |
| `delivery.release_source` | Choice: `auto`, `github_releases`, `github_tags`, `generic`, `none` | `auto`: `github_releases` for a `github.com` key, `generic` otherwise | `project_delivery.release_source` |
| `delivery.tag_pattern` | Text: a tag glob such as `v*`, at most 64 characters, the form's pattern | `""` (every tag) | `project_delivery.tag_pattern` |
| `delivery.deploy_source` | Choice: `auto`, `github_deployments`, `generic`, `none` | `auto`: `github_deployments` for a `github.com` key, `generic` otherwise | `project_delivery.deploy_source` |
| `delivery.required_environment` | Text: an environment name, the form's pattern | `production` | `project_delivery.required_environment` |

Each is `per_project: true` and `from_file: true`, so `axle.toml` and `.axle/config.toml`
may set them. None is gated: the Project page form has no approval step today.

`auto` is new. An All projects default cannot name GitHub for a project whose key is not on
GitHub, so `auto` keeps today's key-derived behaviour as the default.

**Not settings:**
- `repo` and `github_enabled` are derived from the project key.
- The **signal webhook** (`delivery_hooks`: the signing secret and its URLs) stays per
  project. A shared default secret would let one project's reporter sign another's
  signals. It is shown in the section as a **Set here** row with Rotate secret… and
  Delete….

**Impact for task 9b:**
- **Registry:** five `KeySpec`s in `src/settings.rs` (`KEYS` grows from 94 to 99), with
  checks that reuse the form's validation. `section_of` becomes the key-to-section table.
- **Migration (expand):** a timestamped migration in both backends backfills each
  `project_delivery` row into project-scope settings, writing only values that differ from
  the built-in default (`auto` for sources that match the key).
  - It must be idempotent (`ON CONFLICT DO NOTHING`).
  - On Postgres it loops over scopes with `set_config('axl.scope_id', …)`.
  - On SQLite every insert names `scope_id`.
- **Reads move** to `settings::effective`: the delivery engine's stage moves, the
  release and deploy signal matchers, the board's stage columns, and `ProjectDelivery`
  consumers. For one release, the Project page's old form route writes both the settings
  and `project_delivery`, so a rolled-back binary still reads correct values.
- **Contract, at least one release later:** drop `project_delivery`'s five columns (keep
  `project_id` if anything else still keys off it), and remove it from the archive export
  (`src/store/archive.rs`) in the same step.
- **API:** `settings_get` (MCP), `/v1` settings and `axl config validate` pick the keys up
  from the registry with no new endpoint. The `/ui/projects/{id}/delivery` POST route
  redirects to Settings once the editor moves.
- **Docs:** `docs/configuration.md` (the keys, `auto`, the backfill) and `docs/web-ui.md`
  (the section moved from the Project page), in the same change.
- **Tests:** a `store_matrix!` test that the backfill writes only overrides, and an
  effective-value test that `auto` resolves by key.

## Open questions

None open. Rounds 2 and 3 answered them: Fleet stays a group, Release and deploy gets All
projects defaults, and projects read `org › repo`.
