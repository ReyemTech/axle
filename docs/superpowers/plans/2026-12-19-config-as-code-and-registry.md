# Plan: config as code, the extension registry and agent context sources

Design: `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md` (section numbers
below are its sections).

One PR per step. Every step updates the user docs it touches in the same PR, adds its tests
to the area binary that owns the file (`tests/areas/<area>.rs`), and runs `just lint` once
at the end. New store behaviour gets `store_matrix!` tests. New tables follow the scoped
table rules in `AGENTS.md` ("Migration versions"): `scope_id`, both SQLite triggers,
Postgres row-level security and a scope-led index, `store::PURGE_ORDER`, additive only,
`YYYYMMDDHHMM_name.sql` in both directories.

## The consolidated list

The registry plan's 26 steps become 15 PRs. Step ids keep the old numbers, so `R2+3+11` is
old steps 2, 3 and 11 in one PR. Three stay alone for security review: **R4** (settings
layers), **R12** (the egress guard) and **R20** (the MCP proxy). Agent-context steps keep
their v5 numbers as `S<n>`; S0, S4 and S5 are merged into R1 and R2+3+11.

The grouping of the other steps is this plan's reading of "26 to 15": only the three
separate PRs and the two merges above were given.

| # | Step | Title | After |
|---|---|---|---|
| 1 | R1 | `docs: config as code and registry design` (this PR; includes S0) | — |
| 2 | R2+3+11 | `feat(store): config snapshots, pending changes and registries, with forge file reads` (includes S4, S5) | R1 |
| 3 | **R4** | `feat(settings): workspace and repo layers with locks` | 2 |
| 4 | R5+6+8 | `feat(config): bind a workspace repo and sync config files` | 3 |
| 5 | R7 | `feat(ui): setting sources, locks, config errors and pending changes` | 4 |
| 6 | R9+10 | `feat(ui): Registry tab with rule descriptions` | — |
| 7 | **R12** | `feat(registry): axl registry add, list, refresh, disable, remove, behind the egress guard` | 2 |
| 8 | R13+14 | `feat(registry): approvals, kill switches and enables from files` | 5, 6, 7 |
| 9 | R15+16 | `feat(registry): preset, price and settings packs` | 8 |
| 10 | R17 | `feat(registry): check-rule and instruction packs as proposed tasks` | 8 |
| 11 | R18+19 | `feat(engine): declarative registry rules, registry and repo-local` | 8 |
| 12 | **R20** | `feat(mcp): proxied extension tools` | 7, 8 |
| 13 | R21+22 | `feat(engine): remote fact providers and action handlers` | 7, 11 |
| 14 | R23 | `feat(events): outbound event webhooks` | 7, 8 |
| 15 | R24+25 | `feat(registry): remote task feeds and extension links` | 7, 8 |

Later, not counted: R26 `feat(config): open a PR from a UI settings edit`.

**Parallel:** 6 beside 2 to 5. 7 beside 3 to 5. 9, 10, 11, 12, 14 and 15 are independent
once 8 is in. **Can be cut:** the `validate` half of 4, 10, the repo-local half of 11, the
price half of 9, any of 12 to 15.

**Hot files.** `src/settings.rs` (3, then 5, 9), `src/http/forge.rs` (4),
`src/delivery/engine/rules.rs` and `registry.rs` (6, 11, 13), `src/mcp/mod.rs` (12, S9,
S11, S16), `src/ui/needs.rs` (5, 8, 14, S8, S16). Steps that share one are serialised in
the order above.

## Registry steps

### 1. R1 — design (this PR)

- Files: this plan and the spec.
- Done when: the gated-key list is final (spec section 4), every "Not checked" item is
  settled or listed as an open question, and the spikes are recorded.

### 2. R2+3+11 — store and forge reads

- **Forge.** `GithubClient`: `file_at(repo, path, commit)` (`GET /repos/{o}/{r}/contents/
  {path}?ref=`), `tree_at(repo, commit)` (`git/trees/{sha}?recursive=1`, as
  `src/delivery/github/rebuild.rs:140` but with the read credential; a truncated tree is an
  error) and `blob(repo, sha)`. All through the engine transport, so they share its ETag
  cache and budget.
- **Third-party repos.** First task of the step: check by hand, once, whether an App
  installation token reads a public repo outside its installation (open question 3). Then
  either let the resolver pick any installation of the scope for a public read, or return
  "needs a read token" with a clear message.
- **Store area `config`:** `config_bindings`, `config_snapshots`, `config_snapshot_files`,
  `config_blobs`, `config_values`, `pending_changes`. **Store area `registry`:**
  `extension_registries`, `extension_approvals`, `extension_audit`. Each: the trait methods
  in `src/store/mod.rs`, types in `src/store/<area>.rs`, bodies in both backends, delegates,
  `metered.rs`, `tests/common/pausing_store.rs`.
- **Prune** for snapshots and blobs, in the hourly engine prune's pattern (spec section 5).
- Tests: `github_client` (the three reads against the stub, ETag reuse, truncated tree,
  oversize file); `store_config` and `store_registry` with `store_matrix!` (snapshot is
  append-only, same blob SHA is a no-op, a pending change has one winner under a race,
  prune keeps the live and last good snapshots); `store_scope`, `pg_rls`, `migrations`.
- Docs: `architecture.md` (store areas).

### 3. R4 — settings layers with locks

- `src/settings.rs`: `Source::{Workspace, Repo}`; `KeySpec` gains `gated` and `from_file`,
  set per spec section 4; `Effective::resolve_layers`; `EffectiveSetting.{workspace, repo,
  locked}`; `SettingError::Locked`; the TOML-to-key walk (spec section 3, "Dotted keys").
- `src/service/settings.rs`: `effective` and `all_effective` load `config_values` and the
  lock list through the settings cache (`src/store/cache.rs`); `set` refuses a locked key.
- Move the three direct `Effective::resolve` callers to the wrappers
  (`src/ui/settings.rs:450,452`, `src/service/delivery/merge_guard.rs:189,194`,
  `src/service/delivery/auto_merge.rs:1722`).
- The kill switch under a lock, as the owner decides (open question 1).
- No file is read yet: with an empty `config_values` every result is unchanged.
- Tests (unit, in `src/settings.rs`): every pair of layers resolves in order; a lock beats
  layers 3 to 5; a repo row for a `per_project = false` key is dropped; no registered key is
  a dotted prefix of another; every key is classified gated, from-file or neither on purpose
  (the counts 33 / 8 / 24); object-valued keys read from nested TOML. `ui` settings tests
  pass unchanged. `delivery_merge_guard`: the guard still pauses with `delivery.auto_merge`
  locked.
- Docs: `configuration.md` (layers, locks, the gated list).

### 4. R5+6+8 — bind and sync

- `src/delivery/engine/github/webhook.rs`: read `repository.default_branch`; a new hint for
  a default-branch push. `src/http/forge.rs` (`apply_in_scope`): set `pending_commit`.
- `src/service/config_sync.rs`: the leader job (nudged by the push, hourly with the forge
  refresh, and on the reconcile interval while webhooks are unhealthy): fetch, validate,
  snapshot, write ungated values, open pending changes, publish `SettingsChanged`.
- Binding: `POST /v1/admin/config/bind`, Settings → *Config repo* with the project picker,
  and `axl config bind|status|sync|validate` (`src/cli/config.rs`).
- Tests: `engine_hints` (a default-branch push sets the pending commit; a tag or another
  branch does not); `config_sync` (a malformed file keeps the last good snapshot; a gated
  key opens one pending change and keeps the old value; deleting the file is a change; a
  doubled webhook is a no-op; a trusted workspace repo applies gated keys; a file naming a
  never-from-file key is refused whole); `cli` (`config validate` on good and bad files).
- Docs: `configuration.md`, `cli.md`, `security.md`, `http-api.md`.

### 5. R7 — settings UI

- `src/ui/settings.rs`, `templates/`: source per row, lock label, override badge with
  Reset, file error line. `src/ui/needs.rs`: the pending-change card (Approve, Reject) and
  the file-error card.
- Tests: `tests/ui/settings.rs`, `tests/ui/needs.rs`; the card count in the top bar.
- Docs: `web-ui.md`.

### 6. R9+10 — Registry tab

- A description per built-in rule, in a table keyed by rule id beside
  `src/delivery/engine/owners.rs` (no trait method). `RuleView` gains `description`
  (`src/service/engine_api.rs:138-146`), so `GET /v1/engine/rules` and `axl engine rules`
  show it.
- `src/ui/engine.rs`: a third `ENGINE_TABS` entry, Registry, listing the built-ins.
- Tests: `engine_api` (every registered rule has a description); `tests/ui/engine.rs`.
- Docs: `engine.md`, `web-ui.md`.

### 7. R12 — registry CLI and the egress guard

- `src/egress.rs`: spec section 9, the only way to build a client for an extension.
- `src/service/registry.rs`: add (resolve `owner/repo[@rev]` to a commit, read and parse
  `axle-registry.toml`, compute entry checksums), list, refresh, disable, remove; audit rows.
  `/v1/admin/registry/*`; `axl registry add|list|refresh|disable|remove`
  (`src/cli/registry.rs`).
- Reading the manifest uses the forge reads from step 2, not the egress guard; the guard is
  for tier 3 calls. It ships here so it is reviewed before anything calls out.
- Tests: `egress` (each refused range, IPv4-mapped forms, a redirect, a name that resolves
  to one public and one private address, a rebinding resolver, a host not in the
  permissions, a non-443 port, the proxy env ignored; and a test that no extension module
  builds its own `reqwest` client); `registry_service` (bad manifest, oversize manifest, a
  changed checksum, a duplicate name); `cli`.
- Docs: `cli.md`, `security.md`, a new `docs/registry.md`.

### 8. R13+14 — approvals and enables

- Registry tab: third-party registries, "untrusted · from owner/repo", the approval screen
  with permissions in words, update and re-approval with the difference, kill switches per
  extension and per registry, the audit view. CSRF on every POST.
- Files: `[[registry]]` and `[extensions] enable|disable` from `axle.toml` and
  `.axle/config.toml` (in `config_sync`), each a pending change unless already approved for
  the project.
- Tests: `tests/ui/engine.rs`; `config_sync` (an enable of an unapproved extension waits; a
  repo file cannot subscribe to a registry); `store_registry` (a refresh never changes an
  approved extension).
- Docs: `registry.md`, `web-ui.md`.

### 9. R15+16 — packs

- `tier-preset` (writes `delivery.auto_merge_presets` through `service::settings::set`),
  `settings` (a diff; each key follows the gated and never-from-file lists), `prices`
  (`PriceTable::with_override`; open question 6).
- Tests: `registry_packs` (a settings pack naming a never-from-file key is refused; a gated
  key in a pack waits; a preset pack over 50 presets is refused; prices change no stored
  cost until `axl usage reprice`).
- Docs: `registry.md`.

### 10. R17 — proposed tasks

- `check-rules` and `instructions` packs create a task through
  `TaskService::create_from_source`, the text framed as untrusted data, never applied.
- Tests: `registry_packs` (the task body holds the framed text; a pack over 65,536 bytes is
  refused; approving twice makes one task).
- Docs: `registry.md`.

### 11. R18+19 — declarative rules

- `src/delivery/engine/decide/registry_rule.rs`: the one `registry` rule in
  `RuleRegistry::builtin()`; the condition evaluator and the field allow-list.
  `src/delivery/engine/rules.rs`: load the project's approved rule set and pass it as
  `extensions["axle.registry"]`. `src/delivery/engine/registry_handler.rs`: the
  `axle.registry` handler, one ledger row per entry, shadow entries recorded only.
- Repo-local: `[[extension]]` rules named `local.*` and `.axle/presets/*.toml`, tier 1 and
  2 only.
- Tests: `engine_decide` (each comparison; an unknown field path refuses the rule at
  approval, not at run time; a missing fact is false, not an error; the rule order test
  with 15 rules); `engine_effects` (a shadow entry writes nothing; one entry's failure does
  not repeat another's comment; the action list excludes merge, approve and complete);
  `config_sync` (a repo-local `fact` or `net:` permission is refused).
- Docs: `engine.md`, `registry.md`.

### 12. R20 — the MCP proxy

- `src/mcp/proxy.rs`: an rmcp streamable-HTTP client per extension per replica, built on
  the egress guard; tools as `ext.<extension>.<tool>`; the definition hash checked on
  connect and compared with the approval; rate limit, timeout, size cap; framed output; an
  audit row per call. `src/mcp/mod.rs`: `list_tools` resolves the caller for proxied tools.
- First task: check that Claude Code, Codex and OpenCode accept a tool name with dots;
  otherwise use `ext_<extension>_<tool>`.
- Tests: `mcp_proxy` against a fake MCP server (a changed description stops the extension;
  a project without the approval does not see the tools; no Axle header reaches the remote
  server; the kill switch stops the next call; a slow server times out).
- Docs: `mcp-tools.md`, `registry.md`, `security.md`.

### 13. R21+22 — remote facts and actions

- One `ObserverExtension` with key `registry` (spec section 8); one remote branch in the
  `axle.registry` handler for `action` extensions: the payload and PR key, HMAC-signed,
  once per idempotency key.
- Tests: `engine_extend` (a slow provider does not fail the observe; an oversize or
  mistyped fact is dropped; facts of an unapproved project are not written);
  `engine_effects` (a remote action is sent once across a retry).
- Docs: `engine.md`, `registry.md`.

### 14. R23 — event webhooks

- `src/events_public.rs`: the `axle.event/1` mapping (spec section 10).
  `src/service/event_sinks.rs`: a cursor per sink over the outbox, signing, backoff,
  switch-off; the *Needs you* card.
- Tests: `events` (every `Event` variant is either mapped or listed as internal, so a new
  variant fails the test until it is classified; no mapped payload holds a title, body or
  path); `event_sinks` (order per sink, retry, switch-off, signature).
- Docs: `registry.md`, `http-api.md`.

### 15. R24+25 — task feeds and links

- The runner holds a list of `TaskSourceAdapter`s; a `RemoteFeedSource` polled through the
  egress guard, bound per project in `project_task_sources`. `link` extensions: an https
  URL template on task and PR pages, opening a new tab.
- Tests: `task_sources` (feed text is escaped as data; a removed item changes nothing by
  itself); `tests/ui/tasks.rs` (a link renders with `rel="noopener"`, and a template that
  is not https is refused at approval).
- Docs: `task-sources.md`, `registry.md`.

## Agent-context steps that remain

Shipped: S1 and S2 (#604). Open: S3 (#613). Merged into the registry steps: S0, S4, S5.

| Step | Title | Files | Tests | After |
|---|---|---|---|---|
| S3 | `feat(ui): Agent context page` | #613, another agent's | — | — |
| S6 | `feat(sources): subscribe to a repo for all projects or some` | `sources` table; `src/service/sources.rs`; Agent Skills layout; `always`; the first-approval card; the official marketplace as a built-in source | `store_sources` (one source per repo per scope; a second add widens `applies_to`); `sources_service` (caps, dropped parts, stripped frontmatter) | 2 |
| S7 | `feat(sources): read plugin and marketplace layouts, external entries included` | `src/service/sources/layout.rs` | `sources_layout` on fixtures of the four layouts; an entry pinned by `sha`; a command with an outside `@` include is refused | S6 |
| S8 | `feat(sources): poll sources and open update changes with diffs` | the config sync job; `pin` and `review` | `config_sync` (a commit outside the path raises no card; a newer commit replaces the open card; a moved tag is an update) | S6, 4 |
| S9 | `feat(mcp): skill_get and the skill list in whoami` | `src/mcp/tools.rs` (26 tools); `GET /v1/skills/{name}/{path}` | `mcp` (answers for the session's project only; a disabled skill is absent) | S6 |
| S10 | `feat(ui): skills, sources and pending diffs on Agent context` | on #613's page | `tests/ui/settings.rs` | S3, S8, 5 |
| S11 | `feat(mcp): serve skills with the MCP Skills extension` | `src/mcp/mod.rs` (`enable_resources`, `enable_skills`, `list_skills`, `get_skill`, `read_resource`); the bridge forwards them. First task: run Claude Code against it and record the skill name it shows | `mcp` (digests match the stored blobs); `bridge` | S9 |
| S12 | `feat(cli): axl sources add, list, refresh, remove, validate` | `src/cli/sources.rs` | `cli` | S6 |
| S13 | `feat(sources): turn a source or skill off for one project` | `source_disables`; UI, CLI, `source:` locks | `store_sources` (a locked source cannot be disabled or shadowed) | S6, 3 |
| S14 | `feat(sources): inventory what a plugin runs at a commit` | the contents card | `sources_layout` (every hook, server, `bin/` file and agent of a fixture is listed) | S7 |
| S15 | `feat(hook): report expected plugins installed on this machine` | `src/hook/`: read `installed_plugins.json`; fail open | `hook` (a missing or malformed file reports nothing and never fails a start) | S7 |
| S16 | `feat(mcp): ask the user to install an expected plugin` | `plugin_answer` (27 tools); `plugin_installs`; the hook text and `whoami`; the commit check | `mcp`; `hook` (at most three questions; the command is built from validated names only) | S14, S15 |
| S17 | `feat(sources): ask to update an installed plugin` | as S16 | `hook` | S16 |
| S18 | `feat(ui): plugin installs by machine and project` | Agent context → Installs | `tests/ui/settings.rs` | S16 |
| S19 | `feat(hook): detect and ask on Codex and OpenCode` | First task: run `codex plugin list --json` and record its shape | `adapter_codex`, `adapter_opencode` | S16 |
| S20 | `feat(mcp): offer to switch off an installed plugin a project disables` | the hook text; `--scope local` | `hook` | S13, S16 |
| S21 | `feat(config): sync instructions and sources from the workspace repo` | `[[sources]]` and `instructions.md` in `axle.toml`'s repo | `config_sync` | 4, S6 |
| S22 | `feat(config): repo skills and sources in .axle/` | `.axle/skills/`, `[[sources]]`, the `disable` lists, all gated | `config_sync` (`applies_to` in a repo file is refused; a source from a repo file is never `auto`) | S21 |
| S23 | `feat(sources): auto-update policy for trusted owners` | `auto`, its fallbacks, one-click revert | `config_sync` | S8 |
| S24 | `feat(registry): source entries pinned by digest` | the `source` kind | `registry_service` | 8, S6 |
| S25 | `feat(fleet): instructions and skills for headless runs` | channel F. First task: check `--add-dir` under `claude -p` | `cli` | S9 |
| S26 | `feat(fleet): auto_install approved plugins on headless runs` | `CLAUDE_CODE_PLUGIN_CACHE_DIR` per run | `cli` | S16, S25 |
| S27 | `feat(sources): personal sources and instructions per member` | Blocked: needs hosted members, which do not exist | — | a members design |

**Parallel:** S6 as soon as step 2 is in; S7, S9, S12 after S6; S14 and S15 after S7.
**Can be cut:** S12, S17 to S20, S22 to S27.

## Before step 2 starts

The owner answers the spec's open questions 1 to 4. Questions 5 to 7 can wait until the
steps they touch.
