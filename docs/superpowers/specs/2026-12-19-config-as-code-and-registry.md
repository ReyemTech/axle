# Config as code, the extension registry and agent context sources

**Status:** design. This document is plan step 1 (Registry 1 + Skills 0, `axl-690b7fec`);
nothing here is built yet. The plan is
`docs/superpowers/plans/2026-12-19-config-as-code-and-registry.md`.

It consolidates two approved plans: the registry plan (v5, option A: settings as code first,
then the registry on top) and the agent-context plan (v5, consolidated as v6 A). Read against
`origin/main` at `e574c93c`. Citations are `path:line` at that commit.

**Naming.** The owner's decision: it is the **registry** everywhere. `axl registry add
owner/repo`, the manifest `axle-registry.toml`, the **Registry** tab, the table
`extension_registries`. Earlier drafts said "catalogue" and "tap"; neither word is used.

## Goal

1. Settings can live in git: a workspace repo sets and locks, a repo's `.axle/config.toml`
   adjusts, the UI stays on top, and anything risky still waits for the owner.
2. Third parties can publish extensions in a registry. Adding a registry installs nothing;
   the owner approves each extension, per project. No third-party code runs in Axle or on an
   agent machine.
3. A workspace or project can subscribe to a repo of skills or plugins. Axle serves what is
   only text and asks the user before a harness installs anything that runs.

## What already exists

| Thing | Today | Used for |
|---|---|---|
| Settings | 65 keys (`src/settings.rs:296`); `Effective::resolve(user, project)` (`:1809`); `Source { Default, User, Project }` (`:79`) | Two more layers fit the same resolver |
| `KeySpec::enforced` (`:146`) | "this release acts on the key", not a lock | The lock is a new word, **locked** |
| `per_project` (`:145`) | A project row for a `false` key is dropped on read (`:1826-1828`) and refused on write (`:1159-1163`) | A repo file may not set those keys; same check |
| Workspace | A scope (`src/store/scopes.rs:1-13`); SQLite holds one, Postgres several | One workspace repo per scope |
| `.axle/` | `.axle/rules.toml` (`src/check/mod.rs:21,69`) and `.axle/specs/*.toml` (`src/check/specs.rs:122`), both read on the dev machine by `axl check` | Unchanged; `config.toml` sits beside them |
| Push webhook | `POST /v1/forge/{forge}/webhook` (`src/http/forge.rs:67`); `Push { git_ref, after, deleted }` (`src/delivery/engine/github/webhook.rs:380-386`) | The sync trigger |
| Reading a repo file | No code reads `/contents/` or a blob. One tree read exists, with the merge credential (`src/delivery/github/rebuild.rs:140`) | One new forge call |
| Agent instructions | `agent.instructions`, owner and project layers, `GET /v1/context` with an ETag, `bundle_rev`, SessionStart injection with a cache (#604; `src/service/context.rs`, `src/hook/instructions.rs`, `docs/concepts.md` "Agent context") | Sources add to this bundle; nothing here re-specifies it |
| Agent context page | #613, open | Sources, skills and installs get sections on it |
| Engine | 14 built-in rules, registry built once at start (`src/delivery/engine/registry.rs:78-100`, `src/http/mod.rs:440`) | One more compiled-in rule |
| Official marketplace | `ReyemTech/axle-plugins`, a Claude Code marketplace named `reyemtech` | The default install source |

## 1. Settings layers and locks

Lowest to highest. A higher layer wins, unless the key is locked.

| # | Layer | Written by | `Source` | Shown as |
|---|---|---|---|---|
| 1 | Built-in default | Axle | `Default` | `default` |
| 2 | Workspace repo `axle.toml` | A merge to its default branch | `Workspace` (new) | `workspace repo @ abc123` |
| 3 | Owner defaults | The owner, in the UI | `User` | `user` |
| 4 | Repo `.axle/config.toml` | A merge to the repo's default branch | `Repo` (new) | `.axle/config.toml @ def456` |
| 5 | Project override | The owner, in the UI | `Project` | `project` |

- **Lock.** `axle.toml` lists keys under `lock`. A locked key takes the workspace value;
  layers 3 to 5 are ignored for it and the UI shows it read-only with the commit. **A lock is
  absolute**, not "may only tighten": no per-key ordering exists to get wrong.
- **A lock needs a value.** A key listed in `lock` without a value in `[settings]` locks the
  built-in default.
- **A UI write to a locked key is refused** (`SettingError::Locked`), so a stored row never
  silently loses.
- **Run-time stops still work under a lock.** Two writers change settings at run time: the
  auto-merge guard writes the owner row of `delivery.auto_merge_paused`
  (`src/service/delivery/merge_guard.rs:222-231`), and the autonomy kill switch writes the
  project row of `work.autonomy` (`src/service/autonomy/mod.rs:1279-1295`).
  - `delivery.auto_merge_paused` can never be set or locked from a file (section 4), so the
    guard is untouched.
  - A lock on `work.autonomy` would make the kill switch a no-op. So the kill switch gets its
    own stop: a project row `work.autonomy_stopped` that autonomy reads before the mode and
    that no file can set or lock. See open question 1.
- **The UI stays on top** because the owner is the highest trust. A UI value over a file
  value shows "overrides `.axle/config.toml`" with a one-click reset.
- **File values are never written to the `settings` table.** Approved file values are kept in
  their own table, `config_values`, keyed by layer. Removing the file removes the layer.
- **Resolver.** `Effective::resolve_layers(workspace, user, repo, project, locks)`;
  `resolve(user, project)` stays as the two-layer form the tests use. `EffectiveSetting`
  gains `workspace`, `repo` and `locked`.
- **Callers do not change.** All but three production reads go through the wrappers
  `service::settings::effective` (`src/service/settings.rs:36`) and `all_effective` (`:248`);
  the file layers are loaded there. The three direct calls move to the wrappers:
  `src/ui/settings.rs:450,452`, `src/service/delivery/merge_guard.rs:189,194`,
  `src/service/delivery/auto_merge.rs:1722`.
- **Cost.** The two new row lists are read through the settings cache
  (`src/store/cache.rs:47`, 30 s, cleared by `SettingsChanged`), so the board, which resolves
  per project, pays nothing more on a warm request.

## 2. The workspace repo binding

- **One per scope**, any repo a credential can read, for example `acme/axle-workspace`.
- **Bound by the owner**: Settings → *Config repo* (the project picker component), or
  `axl config bind owner/repo [--branch main]`. The binding stores the repo's numeric id, its
  full name, the branch, and **trust merges** (off by default).
- It holds `axle.toml` at the root. It may hold `axle-registry.toml` beside it: its own
  extensions are then available without `axl registry add`.
- **Two scopes may bind the same repo** (Postgres). Nothing in the keys prevents a repo
  appearing in two scopes, and a webhook already fans out to every scope holding the
  installation (`src/http/forge.rs:52-61,228`). Each scope keeps its own snapshot, approvals
  and trust flag.
- SQLite and local projects work without one. Nothing requires a file.
- A project's own file needs no binding: the repo is found through `project_forge_repos`.

## 3. Schemas

`axle.toml`, in the workspace repo:

```toml
version = 1
lock = ["delivery.auto_merge", "review.blocking_severity", "source:obra/superpowers"]

[settings]
review.max_rounds = 3
review.blocking_severity = "P2"
delivery.auto_merge = "shadow"

[[registry]]                       # subscription, pinned
repo = "acme/axle-registry"
rev = "4f1c2ab9…"                  # full commit SHA

[extensions]
enable = ["acme.strict-review", "acme.licence-gate"]

[[sources]]                        # section 11
repo = "obra/superpowers"
ref = "main"
applies_to = "all"
```

`.axle/config.toml`, in any repo:

```toml
version = 1

[settings]
review.max_rounds = 2              # per-project keys only
work.require_plan_default = true

[extensions]
enable = ["acme.licence-gate", "local.big-pr-note"]
disable = ["acme.strict-review"]

[[extension]]                      # repo-local; needs no registry
name = "local.big-pr-note"         # must start with "local."
kind = "rule"                      # tier 2; starts in shadow
when = { "change.files" = { gt = 40 } }
action = { kind = "pr.comment", body = "Large PR: consider splitting." }

[sources]
disable = ["pbakaus/impeccable"]
disable_skills = ["impeccable:critique"]
```

- **Dotted keys.** `review.max_rounds = 3` under `[settings]` is, to TOML, the nested table
  `settings.review.max_rounds`. The reader walks the table and stops where the dotted path
  equals a registered key; the subtree there is the value, converted to JSON and passed to
  `KeySpec::validate` (`src/settings.rs:171`), the same check the UI uses. So an
  object-valued key reads naturally:
  `delivery.auto_merge_tiers = { high = ["migrations/**"], default = "low" }`.
  A quoted key (`"review.max_rounds" = 3`) reads the same. This is unambiguous because no
  registered key is a dotted prefix of another; a test pins that.
- **Refused whole.** A parse error, an unknown key, a bad value, an unknown `version`, a key
  from section 4's "never from a file" list, or a file over 128 KiB: the **whole file** is
  refused, the last good snapshot stays in force, and the error shows on the project's
  settings page and on *Needs you*.
- A repo file may not carry `lock`, `[[registry]]`, `applies_to`, or a key with
  `per_project = false`.
- Repo-local presets are files, `.axle/presets/<name>.toml`, in the built-in preset format
  (`src/delivery/engine/tier_presets/*.toml`).

## 4. Trust

`.axle/` is written by agents in pull requests. So:

| Rule | How |
|---|---|
| Only merged content counts | Read at the default branch's head commit. A PR branch is never read |
| Risky changes wait for the owner | A file that changes a **gated** key's effective value opens a **pending change** on *Needs you* with the diff and commit. Until approved, the last approved value stays |
| Gating ignores direction | Any change to a gated key waits, tighter or looser. Deleting the file counts as a change |
| A repo file cannot add network access | Repo-local extensions are tier 1 and 2 only. Tier 3 comes from a registry or the workspace repo |
| The workspace repo is not auto-trusted | Its gated keys also wait, unless **trust merges** is ticked on the binding |
| A file never grants a secret | No key holds a credential today (`src/settings.rs:983-986`: the embeddings key is stored apart). Files cannot name one |
| Malformed never loosens | Section 3, "Refused whole" |
| Check rules | `.axle/rules.toml` stays local: shell commands the server never runs |

### The final gated-key list

Of the 65 keys, **33 are gated**, **8 can never come from a file**, and 24 apply as soon as
they are merged.

**Gated** (a change from a file waits for approval):

| Group | Keys | Why |
|---|---|---|
| Merging | `delivery.auto_merge`, `delivery.auto_merge_tiers`, `delivery.auto_merge_presets`\*, `delivery.auto_merge_release_prs`, `delivery.auto_merge_guard`, `delivery.auto_merge_guard_rate`, `delivery.auto_merge_guard_min_merges`, `delivery.approval_max_growth`, `delivery.allow_ui_merge`, `delivery.auto_complete` | They decide what merges or completes without the owner |
| Writing to the forge | `delivery.write_credential`, `delivery.auto_restack`, `delivery.engine_rules` | Which credential writes, pushes to branches, and which rules act |
| Review policy | all ten `review.*` keys | The bar a change must pass, who reviews, and text posted as the App |
| Guardrails | `guardrails.enforce` | Turns the check gate off |
| Autonomy and plan gate | `work.autonomy`, `work.autonomy_idle_minutes`, `work.autonomy_max_nudges`, `work.autonomy_limit_percent`, `work.autonomy_daily_budget`, `work.autonomy_daily_budget_all`\*, `work.require_plan_default`, `work.auto_start_peer_requests` | Spend, and work that starts without approval |
| Text sent to agents | `agent.instructions` | It is injected into every session |

\* `per_project = false`: settable from `axle.toml` only. Every other gated key is
per-project, so it may come from either file.

**Never from a file** (the file is refused):

| Keys | Why |
|---|---|
| `delivery.auto_merge_paused` | Run-time state the guard writes |
| `findings.embeddings_provider`, `findings.embeddings_endpoint`, `findings.embeddings_model`, `findings.embeddings_region` | They choose a host the server calls, with a stored key |
| `harness.codex.opening_prompt` | Text typed into a harness at start; owner UI only |
| `ui.theme`, `ui.default_view` | The owner's own view |

**Gated things that are not keys:** enabling an extension not yet approved for the project;
a new registry subscription or a changed `rev`; adding, changing or **disabling** a source;
any change to `lock` when the workspace repo is not trusted.

The list is data on `KeySpec` (`gated: bool`, `from_file: bool`); a test fails when a new key
has neither been classified nor defaulted on purpose.

## 5. Sync

1. A `push` webhook arrives. The envelope's `repository.default_branch` is read (it is in the
   payload; `Repository` deserialises only `full_name` today,
   `src/delivery/engine/github/webhook.rs:56`). A push whose `ref` is that branch, on a bound
   or project repo, sets `pending_commit = after` on the repo's row in `config_bindings`.
   This runs inline in `apply_in_scope`, beside the task-source consumer that already runs
   there (`src/http/forge.rs:380-414`). **No new queue**: the binding row is the queue.
2. The leader's sync job takes each row whose `pending_commit` differs from `synced_commit`
   and fetches the file at that commit (the workspace repo: `axle.toml`, and
   `axle-registry.toml` if present).
3. Validate. Store a **config snapshot**: binding, commit, path, blob SHA, parsed config,
   errors, time. Append-only, like task events.
4. Write ungated values to `config_values`; open pending changes for gated ones; publish
   `SettingsChanged`.

- **A snapshot with the same blob SHA is a no-op**, so a missed or doubled webhook is harmless.
- **Fallback.** The hourly forge refresh (`src/service/forge_credentials.rs:467-488`) re-reads
  every bound file; the same job runs on the engine's reconcile interval while webhooks are
  unhealthy (`src/service/forge_webhooks.rs:105-111`). A PAT-only setup uses this path.
- **Cost.** One conditional `GET` per bound file per pass through the engine transport, whose
  304s are not charged (`src/delivery/engine/github/transport.rs:593-594`) and whose budget is
  `delivery.github_budget_percent` (default 60, background reads 75% of that:
  `src/delivery/engine/source.rs:22`). Cold, 200 bound repos cost 200 of about 2,250 requests
  an hour.
- **Caps and retention.** A config file: 128 KiB. A registry manifest: 512 KiB. Snapshots are
  pruned like the engine log (`src/store/engine.rs:146`, hourly, batches of 5,000, 30 days),
  except the live one, the last good one and any an open pending change names. Blobs are
  deleted when no snapshot names them.
- **UI edits do not write back to files.** A UI edit is a layer 3 or 5 value. "Open a PR with
  this change" is the one step left for later.
- `axl config validate` runs the server's validator on a local file, before the push.

## 6. Extension tiers and kinds

| Tier | What | Can | Cannot | Allowed from |
|---|---|---|---|---|
| **1 Packs** | Data | Set presets, settings, prices; propose check rules and instructions | Run anything, call out | Registry, workspace repo, repo `.axle/` |
| **2 Rules** | Declarative engine rules | Read snapshot fields and facts; pick one fixed action | Loop, call HTTP, merge, approve, complete | The same three |
| **3 Remote** | HTTPS services the server calls | Facts, actions, MCP tools, event sinks, task feeds, links | See tokens, reach the tailnet, run in Axle | **Registry or workspace repo only** |
| **4 Sandboxed** | WASM in the server | Later | | |
| **5 Compiled** | `ServerBuilder` (`docs/embedding.md`) | Everything | | It is your binary |

Not offered: harness adapters, hooks, wake drivers, stdio MCP. They run on dev machines.

| Kind | Tier | Packaged as | Notes from the code |
|---|---|---|---|
| `tier-preset` | 1 | A preset TOML in the registry repo | Written to `delivery.auto_merge_presets` (`{"name": {description, high, low, default}}`, at most 50: `src/settings.rs:1344`) through `service::settings::set` (`src/service/settings.rs:112`). No UI editor is needed. The key is gated |
| `settings` | 1 | A key/value list | Shown as a diff; each key follows section 4 |
| `prices` | 1 | The `[[model]]` TOML of `src/usage/prices.toml` | The table is fixed at build today (`src/embed/builder.rs:174`); a pack is applied with `PriceTable::with_override` (`src/usage/prices.rs:215-234`). Costs change only on `axl usage reprice`. Can be cut |
| `check-rules`, `instructions` | 1\* | Text | Become an Axle task holding the text; an agent opens a PR, a human merges |
| `rule` | 2 | Conditions and one action | Section 8 |
| `fact` | 3 | HTTPS endpoint | Fills `extra` on the snapshot |
| `action` | 3 | HTTPS endpoint | HMAC-signed, once per idempotency key |
| `mcp-tool` | 3 | A remote MCP server Axle proxies | Section 13 |
| `event-sink` | 3 | URL and event filter | Section 10 |
| `task-source` | 3 | A feed Axle polls | A second `TaskSourceAdapter`; the runner holds one concrete adapter today (`src/delivery/engine/runner.rs:71,105`) |
| `link` | 3 | An https URL template | Opens a new tab. No panels: the CSP forbids them |
| `source` | — | A pointer to a skill or plugin repo | Enabling one creates a section 11 subscription at the entry's `rev` |

\* Never applied by the server. The task is created with
`TaskService::create_from_source` (`src/service/tasks.rs:973-982`), the same trusted internal
actor task imports use, with the text framed as untrusted data
(`src/service/task_sources.rs:71-81`). A pack over the 65,536-byte body limit
(`src/service/messages.rs:31`) is refused.

## 7. The registry manifest

`axle-registry.toml`, at the root of a registry repo:

```toml
version = 1

[[extension]]
name = "acme.strict-review"         # <owner>.<name>, unique in the registry
version = "1.2.0"
description = "Three rounds, P2 blocks."
kind = "settings"
set = { "review.max_rounds" = 3, "review.blocking_severity" = "P2" }

[[extension]]
name = "acme.licence-scan"
version = "0.4.0"
description = "Reports denied licences."
kind = "fact"
source = "https://api.acme.dev/axle/facts"
permissions = ["pr.read_meta", "pr.read_files", "net:api.acme.dev"]

[[extension]]
name = "acme.licence-gate"
version = "0.4.0"
description = "Comments when a denied licence is found."
kind = "rule"
needs = ["acme.licence-scan"]
when = { "fact.acme.licence-scan.denied" = { gt = 0 } }
action = { kind = "pr.comment", body = "Denied licences found." }

[[extension]]
name = "acme.slack"
version = "1.0.0"
description = "Posts task changes."
kind = "event-sink"
source = "https://hooks.acme.dev/axle"
events = ["task.changed"]
permissions = ["net:api.acme.dev"]
```

- **A registry is a repo read at one commit.** `axl registry add owner/repo[@rev]` stores the
  subscription per scope with the commit. Adding one installs nothing: its entries show on
  the Registry tab marked **untrusted · from owner/repo**.
- **Checksum.** Axle computes each entry's checksum from the entry and the files it names at
  that commit; the manifest does not carry one. An approval stores name, version, checksum,
  registry commit and permissions.
- **Updates.** A refresh never changes an approved extension. A new version is an "update
  available" row: the same permissions is one click; more permissions or a new host is the
  full approval screen with the difference.
- **Permissions** are words the approval screen says in full: `pr.read_meta`,
  `pr.read_files`, `pr.read_diff`, `pr.comment`, `pr.label`, `task.note`, `net:<host>`.
- **Kill switch** per extension and per registry, in the UI and `axl registry disable`,
  checked on every call.
- **Audit.** An append-only `extension_audit` table: registry added, approved, updated,
  disabled, and each call (who, which extension, outcome; no payloads). No audit table exists
  today.
- **The built-ins are listed too**, marked "built-in", with a description. `Rule` has `id()`
  and `label()` only (`src/delivery/engine/registry.rs:25-53`); descriptions are a table
  keyed by rule id beside `owners.rs`, not a trait method.

## 8. The one compiled-in `registry` rule and its handler

The rule registry is built once and `Rule::id()` is `&'static str`, so rules cannot be loaded
per project. **No `Rule` trait change is made.** Instead:

- **One rule, id `registry`,** is added to `RuleRegistry::builtin()`. It evaluates the
  project's approved declarative rules.
- **How it gets them.** `RuleContext::extensions` (`src/delivery/engine/decide/mod.rs:1008`,
  a `HashMap<String, Value>`) already exists and is always empty in production: only
  `RulePass::with_extensions` sets it (`src/delivery/engine/rules.rs:515`) and nothing calls
  that. The rule pass already loads the project's settings per PR
  (`src/delivery/engine/rules.rs:1864-1865`); it also loads the project's approved rule set,
  cached, and passes it as `extensions["axle.registry"]`. `decide` stays sync and pure.
- **One action.** A `Decision` holds one `Action` (`src/delivery/engine/decide/mod.rs:744-753`).
  The rule returns one `ActionKind::Custom { kind: "axle.registry", payload }` whose payload
  lists every matched entry: extension, version, action, and `shadow` or `live`.
- **One handler, kind `axle.registry`,** registered at engine start like `axle.pr_labels`
  (`src/delivery/engine/runner.rs:115-123`). For each entry it claims its own row in the send
  ledger (`engine_sends`, key from extension, version and head SHA), so one entry's failure
  does not repeat another's write. A `shadow` entry is recorded and not performed.
- **Shadow or live is stored on the approval**, not in `delivery.engine_rules`. The
  `registry` rule itself is always engine-owned.
- **Actions a registry rule may pick:** task note, PR comment, label, and an approved remote
  `action` extension. Never merge, approve or complete.
- **Conditions** are a flat map of field path to one comparison (`eq`, `ne`, `gt`, `lt`,
  `in`, `matches` as a glob), all of which must hold. Paths are an allow-list of snapshot
  fields (`change.files`, `change.additions`, `change.labels`, `ci.state`, …) and
  `fact.<extension>.<field>`.
- **Facts.** One compiled-in `ObserverExtension` with key `registry` calls the approved fact
  providers for the repo's projects and writes `extra["registry"][<extension>]`. The trait
  exists (`src/delivery/engine/extend.rs:45-53`), runs before the snapshot is stored, is
  capped at 5 s and four at a time (`extend.rs:20-22`), and `extra` is persisted with the
  snapshot (`src/delivery/engine/model.rs:457-463`). Every rule's `decide` receives the
  snapshot, so facts reach the `registry` rule. **No built-in rule reads `extra["registry"]`**,
  so no fact can cause a merge. Facts are size-capped (16 KiB an extension) and typed.
- **No webhook rule kind.** A fact provider (async) writes; a declarative rule (pure) reads.
- **The reviewer stays settings only.** `ReviewService` is Codex-specific beyond the login
  and message (`src/delivery/engine/review.rs:84-114,221-235`, `runner.rs:137`); a reviewer
  with another output format is tier 5.

## 9. The egress guard

Axle's server is tailnet-only, and no outbound call today checks where it goes. Every tier 3
call goes through one module, `src/egress.rs`, and nothing else may build a client for an
extension (a test greps for it).

| Check | Rule |
|---|---|
| Scheme and port | `https`, port 443 |
| Host | Must equal a `net:<host>` permission on the approval. No wildcards |
| Redirects | Never followed (`redirect::Policy::none()`, as `src/delivery/github/client.rs:693`) |
| Address | The name is resolved once; **every** returned address must be public. Refused: loopback, RFC 1918, link-local (including `169.254.169.254`), CGNAT `100.64.0.0/10` (the tailnet), unique-local `fc00::/7`, `fe80::/10`, IPv4-mapped and NAT64 forms of those, unspecified, multicast |
| Rebinding | The connection is made to the address that was checked, not to the name again |
| Limits | Timeout, response size cap and rate limit per extension |
| Headers | No Axle token, forge credential or `X-Axl-*` identity header leaves. A remote call carries its own per-install HMAC signature |
| Proxy env | `HTTP(S)_PROXY` is ignored for these clients |

It ships as its own PR with its own tests: a bug here is SSRF into the tailnet. The existing
`findings.embeddings_endpoint` client has no such check
(`src/service/embeddings/mod.rs:217-224`); it is owner-only, may point at a tailnet host on
purpose, and is left alone.

## 10. The public event schema for sinks

`Event` is not a stable API (`src/embed/mod.rs:15-16`) and some variants carry text
(`WakeRequested.text`). Sinks get a small versioned schema mapped from it: **ids and states
only, never a title, body, path or prompt.**

```json
{
  "schema": "axle.event/1",
  "id": "evt_…",
  "type": "task.changed",
  "occurred_at": "2026-12-19T08:00:00Z",
  "project": "github.com/acme/web-app",
  "data": { "task": "axl-1a2b3c4d", "status": "review", "kind": "status" }
}
```

| `type` | From | `data` |
|---|---|---|
| `task.changed` | `TaskChanged` | `task`, `status`, `kind` |
| `request.created` | `RequestCreated` | `task`, `state` |
| `request.decided` | `RequestDecided` | `task`, `approved` |
| `message.created` | `MessageCreated` | `message`, `to_kind` (agent, project, human) |
| `delivery.health_changed` | `DeliveryHealthChanged` | `state` |
| `settings.changed` | `SettingsChanged` | `key` |

- Every other variant is internal and is never sent.
- **Delivery:** `POST` through the egress guard, with `X-Axle-Delivery` (the event id),
  `X-Axle-Timestamp` and `X-Axle-Signature: sha256=<HMAC of timestamp + "." + body>` under the
  sink's own secret. At least once, in order per sink, from the outbox with a cursor per
  sink; retried with backoff; the sink is switched off after repeated failures and shown on
  *Needs you*.
- **Events are hints**, as inside Axle. A sink that needs truth reads the API.
- A sink is approved per project and per event type. It leaks metadata on purpose; the
  approval screen says so.
- A new field or type is not a new version. Removing or renaming one is `axle.event/2`.

## 11. Agent context sources

A **source** is a subscription to a git repo of skills or plugins: repo, optional path, a
branch or tag, an update policy and a mode. It is the same mechanism as a registry
subscription (a pinned read, a snapshot, a pending change) with a different reader.

```toml
[[sources]]
repo = "pbakaus/impeccable"
ref = "main"                    # followed; rev = "<sha>" pins
path = ""                       # optional subdirectory
policy = "review"               # pin | review | auto
mode = "auto"                   # auto | serve | install
plugins = ["impeccable"]        # required when a marketplace lists several
applies_to = "all"              # "all" | ["axle", "site"]; workspace file and UI only
always = []                     # serve mode: skill bodies injected at session start
```

**Where it applies**

| Field | Values | Meaning |
|---|---|---|
| `applies_to` | `"all"` or a project list | Which projects' sessions get it |
| audience | workspace, personal | Whose sessions. Not written in a file: it follows from where it was added |

| You want | Layer | UI | CLI | File |
|---|---|---|---|---|
| Every project | 2 or 3 | **Add for all projects** | `axl sources add o/r --all` | `[[sources]]` in `axle.toml` |
| One project | 4 or 5 | **Add for this project** | `axl sources add o/r --project p` | `[[sources]]` in `.axle/config.toml`; `applies_to` is refused there |

- **One owner, one button.** Axle has no per-person identity: no member table, and
  "whoever can sign in to the web UI is the server's owner" (`docs/web-ui.md:497-498`). So
  "all my projects" and "the whole workspace" are the same thing today. The **personal**
  audience (a member's own sources, between layers 3 and 4, with `sources.personal =
  owner_approves | allow | off`) is designed here and built only when hosted members exist.
- **One source per repo per workspace, with one approved commit.** Layers decide where it
  applies and its mode, not its content. A second add of the same repo widens or overrides
  `applies_to` and `mode`; it never creates a second commit to trust.
- **Turning off.** `[sources] disable` and `disable_skills` in `.axle/config.toml`, the same
  toggles on the project's Agent context page, `axl sources disable o/r --project p`. A
  disable from a repo file is a pending change.
- **Lock.** `lock = ["source:owner/repo"]` in `axle.toml`: no lower layer can disable it,
  narrow it or change its mode, and a same-named project skill cannot shadow its skills.
- **Resolution for one session:** every source whose `applies_to` covers the project; apply
  disables from higher layers; re-apply locks. On a skill-name clash the more specific layer
  wins; two sources in one layer with the same skill name: the second is refused until one
  sets `prefix`.

**Layout detection** at the path, first match wins:

| Found | Read |
|---|---|
| `.claude-plugin/marketplace.json` (or `.agents/plugins/marketplace.json`) | Each listed plugin. An entry with an external git source is followed at its `sha`, or its `ref` |
| `.claude-plugin/plugin.json` or `.codex-plugin/plugin.json` | `skills/`, the manifest's skill paths, and `commands/` as skills |
| `skills/<name>/SKILL.md`, or `<name>/SKILL.md` | Agent Skills directories |
| `SKILL.md` | One skill |

**Serve or install.** `mode = "auto"` picks by what the plugin contains at the approved commit:

| The plugin has | Mode |
|---|---|
| Only skills and self-contained commands | **serve** |
| Hooks that do work, agents, MCP or LSP servers, `bin/`, monitors, mods, or skills that need files on disk | **install**, after asking (section 12) |
| `install`, but the harness has no native format for it | **serve** what is self-contained; the rest is listed as dropped |

- A plugin Axle sees installed on the machine is not also served to that session.
- **Never delivered either way:** settings and permissions. `allowed-tools` and `hooks` in a
  served skill's frontmatter are stripped. Claude Code ignores those in MCP skills anyway.
- A command that `@`-includes a file outside the source is refused.

**Updates**

| Policy | On a new commit under the path | Allowed from |
|---|---|---|
| `pin` | Nothing; the row shows "n commits behind" | Anywhere |
| **`review`** (default) | One pending change on *Needs you* with a per-file diff; a newer commit replaces the open card; the approved commit stays live | Anywhere |
| `auto` | Goes live, listed as "changed without review" with a one-click revert | The UI or a trusted workspace repo, for repo owners marked trusted. Never for `mode = "install"`. Falls back to `review` when the update adds a skill or touches a script or an `always` skill |

- **Polling.** A third-party repo sends no webhook. Each source costs one conditional
  `GET …/commits/{ref}` per hour; only changed blobs are fetched, and a commit outside the
  source's path raises no card. Repos the App is installed on use the push webhook.
- **Axle serves its own stored blobs by commit SHA, never by ref.** A moved tag or a forced
  push is an update. A deleted repo keeps serving and shows "unreachable". A changed repo id
  or owner id forces re-approval.
- **The first approval trusts the repo, and the card says so.** It lists every script, URL,
  shell command and hidden Unicode character. For an `install` source the **contents card**
  lists every hook (event, matcher, command), MCP and LSP server, `bin/` file, monitor, mod,
  agent, dependency plugin and npm package, each linked to the file at that commit.
- **Licence.** The source's `LICENSE*` files are stored and served with its skills, and the
  source row shows the licence GitHub reports.

**Caps** (served skills only): `SKILL.md` 64 KB; a skill 32 files and 1 MiB; a source 4 MiB;
50 skills a session; text files only; the composed instructions stay within #604's 8,192
bytes, `always` bodies included. Over a cap the skill is refused whole and listed as dropped.
When the session cap is hit, project entries are kept first, then workspace.

**The official marketplace is a default source.** `ReyemTech/axle-plugins` (marketplace name
`reyemtech`) is built in as a source every workspace starts with: `mode = "install"`,
`policy = "review"`, nothing enabled until the owner enables a plugin from it. Its entries are
pinned to reviewed commits, so an install from it is an approved commit by construction. It
can be removed like any source. Two things follow from the spikes:

- An entry must pin with **`sha`**. Today the Superpowers entry carries its commit in `ref`,
  and Claude Code 2.1.351 treats `ref` as a branch or tag: the install fails with "Remote
  branch 522986d… not found". Until that entry is fixed, nothing installs from the official
  marketplace. See open question 2.
- When the plugin a project expects is listed there, the install command names the
  marketplace, not the plugin's own repo.

## 12. Delivery channels and the ask-to-install flow

| Channel | What | Where |
|---|---|---|
| **M** | The MCP Skills extension (`io.modelcontextprotocol/skills`): `skills/list`, `skills/get`, files over `resources/read` | `/mcp` and the bridge |
| **T** | A tool, `skill_get {name, file?}`; the skill list rides in `whoami` and the hook text | Every harness |
| **F** | Files in a per-run directory, added with `--add-dir` | Headless and fleet runs |
| **I** | Install by the harness, after a yes | The agent, in the user's session |

Instructions are not a channel here: they ship in #604 (`GET /v1/context`, `whoami`).

| Harness | Skills |
|---|---|
| Claude Code, interactive | **M**, T as fallback |
| Claude Code `-p`, SDK, fleet | **F**, T |
| OpenCode | **M**, T |
| Codex and the others | **T** |

- **T always works, so M is an upgrade.** Every channel answers for the session's project.
  Nothing is written to `~/.claude/skills`, `~/.agents/skills` or a checkout.
- **M in the code.** rmcp 3.12.0 has the extension: `ServerCapabilities::builder()
  .enable_resources().enable_skills()` and the `ServerHandler` methods `list_skills`,
  `get_skill` and `read_resource`. Axle's server declares tools only today
  (`src/mcp/mod.rs:278`), and so does the bridge's harness side
  (`src/bridge/mod.rs:1486-1487`), so the bridge must forward the skills and resources
  methods too. See "Spike results".
- **Names.** Claude Code names an MCP skill `<server>:<skill>`. What the server part is for a
  plugin-provided server is not documented, so Axle's own text never depends on the prefix:
  the `whoami` list carries each skill's exact name as the harness will show it once that is
  known, and its plain name for `skill_get`.
- Each session records its `bundle_rev`; each served skill its repo, commit and digest.

### Ask to install

**Who approves what**

| Who | Where | Approves |
|---|---|---|
| Owner | Axle UI, once per source and per update | The repo, the commit and the contents card |
| User | Their own session | That it is installed on this machine: the question below |
| Axle | — | Nothing. It builds the command; the agent runs it after the yes |

**The install scope follows `applies_to`:** `"all"` → the harness's user scope, asked once per
machine; a project list → Claude Code local scope, asked per project.

1. **Detect.** `axl hook session-start` reads `plugins/installed_plugins.json` under the
   harness's config directory and reports, for the **expected plugins only**: installed or
   not, scope, version and `gitCommitSha`. No process is spawned; it fails open.
2. **Tell.** The hook text and `whoami` carry, per missing plugin: name, repo, approved
   commit, a one-line contents summary written by Axle, the question and the exact command.
   Text written by the plugin is not included.
3. **Ask**, with the harness's question tool, at most three a session:

   > **impeccable** (pbakaus/impeccable @ 3f2a91c, approved by the owner) is set for all
   > your projects. It runs 3 hooks and a binary. Install it?
   > 1. **Install for all your projects on this machine** 2. **Not now** 3. **Never**

   The body adds: "it will load in every repository on this machine, including ones Axle does
   not know". A project-list source asks "Install for this project". No MCP elicitation is
   used: the question tool works on all three harnesses.
4. **Install**, on option 1, exactly:

   ```sh
   claude plugin install impeccable --marketplace pbakaus/impeccable --scope user --json
   ```

   then the agent tells the user to run `/reload-plugins`. A project-list source uses
   `--scope local` from the repo. Axle builds the line from the validated `owner/repo` and
   plugin name, never from repo text.
5. **Record.** A new tool, `plugin_answer {plugin, answer}`: `installed`, `later` (asked again
   after 7 days or at the next approved version), `never`. An all-projects answer is stored
   per host and harness with no project; a project-list answer per host, harness and project.
6. **Verify.** The next hook run reports the installed `gitCommitSha`. A mismatch with the
   approved commit raises "installed commit not approved" on *Needs you*.

| Harness | `applies_to = "all"` | Project list |
|---|---|---|
| Claude Code | `--scope user`: every repo on the machine | `--scope local`: that repo and its worktrees |
| Codex | `codex plugin add p@m`: machine-wide | The same; the option reads "Install on this machine (all projects)" |
| OpenCode | `opencode plugin add <pkg>`: global config | The same |

| Case | What happens |
|---|---|
| Set for all projects, and a project also lists it | One source, one commit. Installed at user scope counts as installed |
| The user answered **Never** for all projects; a project lists it by name | That project asks once, with the project question |
| **A project disables a plugin installed for all projects** | Serving stops at once. The installed plugin still loads there, so the agent asks once per machine and project: "*site* turns impeccable off. Switch it off in this repo?" On yes: `claude plugin disable impeccable@<m> --scope local` |

- **Refused for install:** command-source and `headersHelper` plugins, and sources Axle
  cannot read (npm, archives). Axle prints the line for the user's own terminal instead.
- **Updates** are asked (**Update / Not now / Skip this version**) and run at the installed
  scope. If the user turned on the harness's own auto-update, Axle does not ask; it reports an
  installed commit ahead of the approved one.
- **Fleet.** No one is there to answer, so `auto_install` is a per-source switch the owner
  sets in the UI only, for workspace sources only. Before a headless run `axl` installs into
  the run's own `CLAUDE_CODE_PLUGIN_CACHE_DIR` and checks the commit; a mismatch fails the run.

## 13. Proxied MCP tools

- Axle proxies a **remote HTTP** MCP server. Tools appear as `ext.<extension>.<tool>`. The
  remote server sees only the arguments the agent sent.
- **Per project.** `list_tools` returns one static list for every caller today
  (`src/mcp/mod.rs:285-303`). Proxied tools are listed only for a caller whose project
  approved the extension, so `list_tools` resolves the caller for that part.
- **Pinned contract.** The tool list (names, descriptions, schemas) is hashed at approval. A
  different hash stops the extension until it is approved again.
- **Replicas.** `/mcp` keeps no session state (`src/mcp/mod.rs:183-212`). Each replica keeps
  its own lazily made rmcp client per extension; the switch, the hash and the audit rows are
  in the store, so replicas need no shared state.
- Rate limit, timeout and size cap per extension. Output is returned framed as information,
  not instructions, like peer messages.
- It ships as its own PR, after the egress guard.

## Data

All tables are scoped (`scope_id NOT NULL`, the two SQLite triggers, Postgres row-level
security, an index led by `scope_id`, an entry in `store::PURGE_ORDER`). Migrations only add.

| Table | Holds |
|---|---|
| `config_bindings` | Workspace or project; repo id and name; branch; trust merges; `pending_commit`, `synced_commit`; last error |
| `config_snapshots` | Append-only: binding or source, commit, path, blob SHA, parsed JSON, errors, state |
| `config_snapshot_files`, `config_blobs` | A snapshot's file list; content-addressed bytes |
| `config_values` | The approved file values in force: layer, project, key, value, snapshot |
| `pending_changes` | Kind, subject, from, to, snapshot, state (`open`, `approved`, `rejected`, `superseded`), who decided and when |
| `extension_registries` | Repo, commit, state |
| `extension_approvals` | Project, registry, name, version, checksum, permissions, `shadow` or `live`, state |
| `extension_audit` | Append-only |
| `sources`, `source_disables`, `plugin_installs` | Section 11 and 12 |

**Pending changes are a new *Needs you* card kind.** No generic approval table exists; cards
are computed from state in `src/ui/needs.rs:842`. The card shows the diff and commit with
**Approve** as its one primary action and **Reject** as an inline disclosure, following the
Needs you component in `DESIGN.md`.

## UI

Follows `DESIGN.md` and `PRODUCT.md`: density kept, a text label beside every glyph, light
and dark themes, every project selection through the picker component.

- **Settings:** each row shows its source ("workspace repo @ abc123"), a lock label on locked
  rows, "overrides `.axle/config.toml`" with Reset, and a file error line. A *Config repo*
  section binds the workspace repo.
- **Engine → Registry** (a third tab beside Health and Activity,
  `src/ui/engine.rs:38-41`): built-in rules with descriptions; registries; entries marked
  "untrusted · from owner/repo" with their permissions in words; approval, update and kill
  switches; the audit view.
- **Agent context** (on #613's page): Sources (repo, ref, policy, mode and why, live commit,
  commits behind, applies to, licence, dropped parts), Skills, Installs (host × plugin).
- **Needs you:** pending changes, file errors, "installed commit not approved", a sink
  switched off.

## Spike results

Run 2026-12-19. Claude Code 2.1.351. Nothing in the real Claude config was touched: every
command ran under `env -i` with `HOME` and `CLAUDE_CONFIG_DIR` pointed at a throwaway
directory, inside a throwaway git repo, and the real files' modification times were compared
before and after.

| Question | Result | How |
|---|---|---|
| Can rmcp declare the MCP Skills extension and protocol revision 2026-07-28? | **Yes, both, in 3.12.0** (the locked version). `SKILLS_EXTENSION_ID = "io.modelcontextprotocol/skills"` (`src/model/skill.rs:21`); `enable_skills()` (`src/model/capabilities.rs:468`); `ServerHandler::list_skills`, `get_skill`, `read_resource_directory` (`src/handler/server.rs:729-751`); the client has them too (`src/service/client.rs:1597,1627`); `ProtocolVersion::V_2026_07_28` is `LATEST` (`src/model.rs:169,176`). The skills methods are refused unless the server also declares resources. `SkillCatalog::from_dir` needs the `skills-fs` feature, which Axle does not need: it serves from the store. Axle's server already branches on 2026-07-28 (`src/mcp/mod.rs:291-292`) | Read the rmcp source |
| What skill name does Claude Code show for a plugin-served MCP skill? | **Not verified.** The docs give `<server>:<skill>` (`docs:pdf`) for a server the user adds, and `mcp__plugin_<plugin>_<server>__<tool>` for a plugin server's *tools*; they do not give the skill name for a plugin-provided server. No server declaring the extension was run | Docs only |
| Which files do `install --scope user` and `disable --scope local` write? | **Verified by running both.** Install at user scope wrote `enabledPlugins["superpowers@spike"] = true` and `extraKnownMarketplaces` to `<config>/settings.json`, an entry (`scope`, `installPath`, `version`, `gitCommitSha`) to `<config>/plugins/installed_plugins.json`, the marketplace to `<config>/plugins/known_marketplaces.json`, and files to `<config>/plugins/cache/<marketplace>/<plugin>/<version>/`. `disable … --scope local` on that user-scope plugin **worked**: it wrote `{"enabledPlugins": {"superpowers@spike": false}}` to the repo's `.claude/settings.local.json`, left the user file unchanged, and `plugin list --json` in that repo then reported `enabled: false` | Throwaway config |
| … in a git worktree? | **Verified.** Run from a worktree, the same command wrote the **main checkout's** `.claude/settings.local.json`; the worktree got no file | Throwaway config |
| Is `settings.local.json` git-ignored? | **Verified.** Claude Code added `**/.claude/settings.local.json` to the user's global git ignore file (`~/.config/git/ignore`) | Throwaway config |
| Can one machine hold a plugin at user and local scope on different versions? | **Yes; which one loads is not verified.** `installed_plugins.json` held two entries for one plugin id: user at 7.1.0 and local at 7.0.2 (with `projectPath`), each with its own cache directory. No session was started | Throwaway config |
| Is a marketplace entry's `sha` honoured? | **Yes, verified.** An entry pinned by `sha` to the v7.0.2 commit, one tag behind the branch head, installed version 7.0.2 with `gitCommitSha` equal to the pinned commit. The docs say "When you set both `ref` and `sha`, Claude Code checks out `sha`" | Throwaway config |
| … and the official marketplace? | **Its one entry does not install.** `ReyemTech/axle-plugins` pins Superpowers with `"ref": "522986d…"` (a commit, in the field for a branch or tag). `claude plugin install superpowers --marketplace ReyemTech/axle-plugins` failed: "Remote branch 522986dabe61efd8bee711a6ffe30df679cf6195 not found in upstream origin". The fix is to put the commit in `sha` | Throwaway config |
| Can a GitHub App token read a public third-party repo? | **Not verified.** GitHub's docs say "Some endpoints can also be used to access public resources without these permissions", and say an installation token "cannot be granted access to repositories that the installation was not granted access to"; no page read states the case of a public repo outside the installation. No App token was used. In Axle's code an App-only setup has **no credential** for such a repo: the App is picked only when its installation covers the repo (`src/store/forge.rs:200-210`), and the stored or env token, which ignore the repo (`src/delivery/github/credentials.rs:277-286`), are the only other tiers | Docs and code |
| What is the rate limit? | Installation token: 5,000 an hour, plus 50 an hour per repository above 20 and per user above 20, to at most 12,500; 15,000 on Enterprise Cloud. A personal token: 5,000. Unauthenticated: 60. `gh api rate_limit` showed `core.limit = 5000` for a user token | Docs, `gh api rate_limit` |
| Is `commits/{ref}` stable under a conditional request? | **Yes, with a user token.** With `Accept: application/vnd.github.sha` the ETag is the commit SHA; the repeat with `If-None-Match` returned 304 and `core.used` did not move | `gh api`, read-only |

## Settled from the code

Every "Not checked" item of the two plans and the versions under them. Items answered in
"Spike results" are not repeated.

| Item | Answer |
|---|---|
| How many callers `Effective::resolve` has; can each load two more layers cheaply | Three production call sites outside the wrappers (section 1); about 80 go through `effective` or `all_effective`. The layers are added in the wrappers and read through the 30 s settings cache |
| Can the webhook hand a default-branch push to a second consumer without a new queue | Yes. A second inline consumer already exists (`src/http/forge.rs:380-414`). `engine_work` cannot hold it: it is keyed by PR number with no work kinds (`src/store/engine.rs:14`). The binding row's `pending_commit` is the queue (section 5) |
| Is the default branch known at webhook time | Not today: it is stored per PR only (`src/domain.rs:1394-1396`). The payload carries `repository.default_branch`; the envelope reads it (section 5) |
| Can a PAT and GitHub Enterprise read file contents the same way | Same code path: one API base per server (`AXL_GITHUB_API_URL`, `src/delivery/github/mod.rs:25,85-88`), `/api/v3` handled (`src/delivery/github/client.rs:2284-2290`), and the token tiers ignore the repo. Not run against an Enterprise host |
| The hourly re-read's cost against `delivery.github_budget_percent` | Section 5, "Cost" |
| Is every gated key `per_project` | All but `delivery.auto_merge_presets` and `work.autonomy_daily_budget_all`, which only `axle.toml` may set (section 4) |
| How `delivery.auto_merge_paused` interacts with a file value | It cannot come from a file (section 4). The guard's own state key, `delivery.auto_merge_guard_state`, is not a registered key and is ignored by the resolver (`src/service/delivery/merge_guard.rs:34,268`) |
| One repo as the workspace repo of two scopes | Allowed (section 2) |
| Dotted TOML keys with object values | Section 3, "Dotted keys" |
| A snapshot's size cap and retention | Section 5, "Caps and retention" |
| Does every rule's `decide` see observer facts; the observe budget; can `RuleContext` carry a project's approved set | Yes; 5 s and four at a time; yes, through the existing `extensions` field (section 8) |
| `PriceTable`'s format; a preset pack without the UI editor | TOML; yes (section 6) |
| How much of `ReviewService` is Codex-specific | Most of it; the registry treats a reviewer as settings only (section 8) |
| Which settings are denied to a settings pack | The section 4 lists; a pack follows the same rules as a file |
| The public event schema's fields | Section 10 |
| Does a pack become a task cleanly | Yes (section 6) |
| `TaskSourceAdapter` with a per-project remote feed | Bindings are already per project (`project_task_sources`); the adapter is one hard-wired type, so the runner holds a list (section 6) |
| rmcp client behaviour across replicas | No shared state is needed (section 13) |
| Do engine marks suit webhook verdicts | Moot: there is no webhook rule kind |
| Does a 4 KB text fit the settings store | Shipped in #604: 4,000 bytes a layer (`src/service/context.rs:15`); the store has no general cap |
| The registry file's name | `axle-registry.toml` |
| The `source:` form in `lock`; `disable` as a gated change | Both adopted (sections 4 and 11) |
| How a session is tied to a member | It is not: no member table exists. The personal audience waits for hosted members (section 11) |
| Do Claude Code's MCP skills support `${CLAUDE_SKILL_DIR}`, `$ARGUMENTS`, supporting files | Supporting files are read "from the server as MCP resources". The docs list what MCP skills ignore: `allowed-tools`, `disallowed-tools`, `hooks`, `model`, `effort`, `context`, `agent`, `background`, `shell`, `paths`, `metadata`, `!` commands, `@` file references, `${CLAUDE_PROJECT_DIR}` and `${CLAUDE_SESSION_ID}`. `$ARGUMENTS` and `${CLAUDE_SKILL_DIR}` are not on that list and not confirmed either |
| Claude Code's marketplace reference | A `github` source has `repo`, `ref`, `sha`; `strict` defaults to true; the version is the manifest's, else the entry's, else the 12-character commit SHA |
| Do the licences need a notice | MIT and Apache-2.0 ask that the licence text travel with copies. Axle keeps and serves `LICENSE*` (section 11) |

**Still not verified** (each is the first test of the step that needs it, and none blocks R1):

- Claude Code's skill name for a plugin-served MCP skill, whether it honours `ttlMs`, and
  what its approval prompt shows (step S11).
- Which copy loads when a plugin is installed at user and local scope on different versions
  (step S16).
- `--add-dir` loading skills under `claude -p`: the docs describe `--add-dir` and do not name
  `-p` (step S25).
- Codex's project switch-off in practice, the JSON of `codex plugin list --json`, and
  OpenCode's per-project off (steps S19, S20).
- Any plugin run over Axle; gsd-core's `plugin` branch beyond its top-level tree.
- Codex's and OpenCode's minimum versions for MCP skills, and whether the other harnesses
  call `whoami` reliably without a hook.
- An App installation token reading a public repo outside its installation (plan step 2; open
  question 3).
- Non-GitHub forges: out of scope.

## Open questions for the owner

1. **The kill switch under a lock.** If `axle.toml` locks `work.autonomy` to anything but
   `off`, the kill switch's project write would be ignored. Proposed: a separate
   `work.autonomy_stopped` project row that no file can set or lock, so a stop always wins.
   The other choice is to refuse a lock on `work.autonomy`.
2. **The official marketplace entry.** `ReyemTech/axle-plugins` pins Superpowers in `ref`,
   which does not install. Change it to `sha` there (a one-line fix in that repo)?
3. **Third-party repos on an App-only setup.** If an installation token turns out not to read
   a public repo it is not installed on, the choices are: require a stored read token for
   third-party sources and registries (recommended: it is already a credential tier), or read
   unauthenticated at 60 requests an hour per server address.
4. **The official marketplace as a built-in default source.** Proposed: listed for every
   workspace, nothing enabled until the owner enables a plugin. The other choice is to show
   it only as a suggestion on the empty Sources list.
5. **A per-workspace approved marketplace** (the agent-context plan's option B: Axle commits
   approved entries, pinned by `sha`, to `.claude-plugin/marketplace.json` in the workspace
   repo, which needs `contents: write` on that one repo). The spike shows `sha` is honoured,
   so it would close the "installed commit not approved" gap. Not in this plan; build it
   after S16?
6. **Price packs.** The price table is fixed at build today. Keep price packs (plan step 9, Registry 15+16+17) or cut them?
7. **The personal audience** waits for hosted members. Confirm it stays out until then.

## Not in scope

WASM (tier 4), stdio MCP config, bridge and hook extensions, signing, a marketplace site,
ratings, paid extensions, per-project switches for built-in rules and core tools, non-GitHub
forges, and writing a UI edit back to a file.
