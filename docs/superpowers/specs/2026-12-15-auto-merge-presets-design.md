# Auto-merge risk-tier presets: design

Task: axl-eab25836. Approved plan: option A (8 built-in presets first, no new MCP tool,
preview from stored PR snapshots).

## Problem

`delivery.auto_merge_tiers` is set per project as globs. Every project falls back to the
built-in default, which fits Axle's own Rust layout. The owner wants presets per stack,
composition (Laravel + React + Helm), a preview on recent PRs, and agent-suggested presets
the human applies in one click. Agents never write settings.

## Decisions

1. **Built-in presets** are TOML data files in the binary
   (`src/delivery/engine/tier_presets/*.toml`, `include_str!`): name, description, `high`,
   `low`, `default`, and `detect` markers (a file glob, optionally a string it contains).
   The first eight: `rust`, `node`, `react`, `nextjs`, `laravel`, `helm`, `terraform`,
   `docs`. Each is high by default. Each has a golden path-to-tier table in tests, because a
   wrong low glob is an unsafe merge.
2. **Custom presets** are one owner-level setting, `delivery.auto_merge_presets`
   (`{name: {description, high, low, default}}`, at most 50). That brings validation,
   history, Undo and agent read access with no migration.
3. **Composition** is stored as names in the tiers value (`"presets": ["laravel",
   "custom:mine"]`) and resolved when read, in `Effective::auto_merge_tiers()`. Layers merge:
   union of `high`, union of `low`, a high glob beats a low one, and the default is high if
   any layer's is. Project lines only add. An unknown name makes every path high, with the
   reason in the auto-merge decision. The matcher (`risk_tiers.rs`) only gains that reason.
4. **Preview** (step 2) runs `classify` over stored PR snapshots (`recent_pr_snapshots`),
   0 GitHub calls; a PR with no file list shows high and why.
5. **Agent suggestions** (step 4) reuse `send_message` with options; Apply is re-checked on
   the server against the stored message, its project and the catalogue, and writes as the
   human.

## Risks

- A release that edits a built-in preset changes live projects: golden tests and a changelog
  line per change.
- An older binary refuses a tiers value with `presets` (an unknown field), so on a rollback
  the project falls back to your defaults' tiers. That is only as strict as your defaults:
  with the built-in default (high) it is safe, but defaults with a low default or fewer high
  globs can let a rollback merge what the project's presets held back. Pause auto-merge
  (`delivery.auto_merge_paused`) before rolling back past this release.
- A deleted custom preset still named by a project makes it all high (step 3 will refuse
  the delete and name the projects).

## Cut or deferred

Preset versions, server-side stack detection, a new MCP tool, project lines removing a
preset glob, per-glob provenance, a stateful first-switch prompt, live API previews.
