# Settings UX brief: global and per-project customizations

Task `axl-565aa983` (React UI 9b, Settings overhaul). The owner's words: "settings screen also
need a full overhaul... it's a mess to do it now.. specially per project customizations".

This brief audits today's Settings and states the job of the new screen. The mockups are in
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

### Scope and source model, as drawn

- **Scope switcher** in the page's head card (the ProjectPicker): **All projects (global)**
  or one project. It is page-local, so the top bar's scope no longer decides what you edit,
  though it is the initial value.
- **Source label in words** on every row. These are the labels the coordinator asked for.
  Their meanings:

  | Label | Layer | Shown in |
  |---|---|---|
  | **Default** | The built-in default | Both scopes |
  | **Config repo @abc1234** | The workspace `axle.toml` | Both scopes |
  | **Server** | Set on this page for all projects (today's "your defaults") | Both scopes |
  | **Project repo @abc1234** | That project's `.axle/config.toml` | Project scope |
  | **Overridden here** | This project's override, with "inherits: <value> from <source>" beside it | Project scope |
  | **Overridden in <project>, +N** | On a global row: which projects override it | Global scope |
  | **Locked by config repo @abc1234** | A lock | Both scopes |
  | **All projects only** | A global-only key viewed from a project | Project scope |

- **Editing** follows The State-Driven Actions Rule.
  - A single-field key (switch, a short choice, a number) edits **inline**. It saves on
    change, and a toast offers Undo. This is today's click count, and the common edit adds
    no click.
  - Any other key opens an **Edit modal** from the row's **Edit…** button. That covers
    lists, JSON, schedules, text and tiers. The modal is titled with the verb, for example
    "Change blocking severity". It holds the value editor (Select, Switch or Input), the
    scope it applies to, and a preview of the effect naming the projects that inherit it and
    the ones that do not, and why. Then Save change.
  - Inline rows also have Edit… for the preview and for a scope choice.
- **Project scope:**
  - an **All / Only overridden (N)** filter;
  - **Reset all overrides…** in the head card's More actions (a confirm that lists them);
  - a **This project** group in the section nav that gathers standing jobs, task sources,
    the signal hook and agent context. This ends problem 5 without moving those editors yet.
- **Overrides across projects:** one table. Rows are the keys any project overrides, and
  columns are Server plus each project. An empty cell reads "inherits", and a set cell shows
  its value. There is a reset per cell, per project column and per key.
- **Pending decisions:**
  - The row shows a **Waiting for you** chip and "config repo @9f3c2e1: P2 → P1".
  - The head card's primary action becomes **Review changes (N)…**. Its modal shows the
    file, commit, from and to, who it affects, then Approve change or Reject change.
  - Refused files and lock changes join the same list, so there is one place to decide.

### Open questions for the owner

- **A.** Keep the label **Server** for the all-projects layer, or use **All projects**?
  "Server" matches the words asked for. "All projects" says the effect and does not suggest
  an environment variable.
- **B.** Inline edits for single-field keys (saves on change, with Undo), or the Edit modal
  for every change? The modal always shows the preview, but adds one click.
- **C.** Should the **This project** group (standing jobs, task sources, hook, agent
  context) move its editors into Settings now, or only link to their current pages until
  later steps?
