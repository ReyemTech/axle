# Delivery engine: rebuilding the GitHub poller

Status: for the owner's approval (builder-reviewed) · Task: axl-f97b6bfe · 2026-12-09

## Why

The GitHub poller (`src/delivery/github/poller.rs`, about 3,300 lines, plus
`src/service/delivery/*`) sits at the centre of Axle's orchestration: it links PRs to
tasks, tracks CI, routes review feedback, requests review rounds, auto-completes tasks,
retargets stacked PRs and follows merges through releases and deployments. It grew one
feature at a time. A full read of it (the poller review, and `poller-map.md`) found 16
problems. Four new auto-merge bugs found this week were the same kind.

Most of them come from four structural causes:

1. **Decisions run on Axle's own copy of state instead of GitHub's current state.** Patch
   hashes, pending-request flags, cached verdicts, pending merges and "armed" flags drift
   from GitHub, and nothing brings them back.
2. **One sequential loop mixes reading, deciding and acting**, under one lock. Each feature
   adds state and side effects to it, so anything that skips an action does so silently.
3. **It polls everything on a fixed timer with one shared token.** About 7–12 REST requests
   go out per open PR every 90 s, with the owner's personal token. That token is shared with
   every agent's `gh` calls, so secondary rate limits are hit. A permission 403 is also
   misreported as a rate limit and pauses the whole source.
4. **Deterministic steps depend on agents.** Review rounds are requested only while a task
   is `claimed`. Until #257, a missing write permission meant nothing was ever posted, and
   nobody was told.

The owner's requirement: this part has to be **deterministic, observable and extensible**,
and it has to scale toward several replicas (HS 2–9) and the hosted product (HivePipe:
many tenants on one service).

## Goals

- **G1. Every decision is a pure function of a fresh snapshot of GitHub's state,** plus a
  small amount of stored history that GitHub can't give back, such as "already acted on
  this head".
- **G2. Every action the engine would take is recorded with its outcome or the reason it
  was skipped,** and is visible on the task and PR. No silent no-ops.
- **G3. Deterministic actions never depend on an agent or a task status:** review-round
  requests, retargets and (later) merges. Agents are told; the engine acts.
- **G4. Reads run in parallel and in batches,** with bounded concurrency per credential,
  and use far fewer requests than today (target: one GraphQL query per repo per reconcile
  for open PRs).
- **G5. Event-driven where possible:** GitHub webhooks trigger reads, and a slow reconcile
  timer catches anything missed.
- **G6. A GitHub App is the first-class credential,** chosen per repo, with PATs as the
  fallback. Onboarding is one command: `axl github app create`, or `axl github token` for
  the PAT path.
- **G7. A safe migration:** the new engine runs in shadow next to the old poller, and its
  decisions are compared with the old poller's before each action is cut over.
- **G8. Ready for scale:** single process now, but the work queue and state live in the
  store, so several replicas (or HivePipe workers) can share the work later.
- **G9. Forge-agnostic** (owner, 2026-12-09). The queue, snapshots, decider, executor,
  marks and shadow comparison work on a neutral model of a change request. Each forge
  (GitHub now; GitLab, Bitbucket and Forgejo/Gitea later) is an adapter that observes into
  that model and performs actions from it. Adding a forge means writing one adapter and its
  credentials, with no change to the rules.

## Non-goals

- Auto-merge itself. #254 and #255 are closed; auto-merge comes back later as engine
  rules (follow-up task axl-bf146c2c), reusing their gate logic and tests.
- Per-user GitHub identity. The owner decided on one bot identity per tenant. No
  user-to-server tokens.
- Building adapters for forges other than GitHub now. The engine itself is
  forge-agnostic (G9), and only the GitHub adapter is built in this project.
- Changing what the delivery stages mean (in_pr → merged → released → deployed) or the
  task status model.

## Anti-goals (failure even if it works)

- The new engine and the old poller both act on the same PR at once.
- A shadow comparison that says "match" because both sides skipped silently. Every skip
  needs a reason on both sides.
- Secrets stored in plaintext, returned by any API, or logged.
- A design that only works with an App or a public URL. Self-hosters with a PAT and no
  inbound webhooks must keep working, with polling only.

## Constraints

- The project rules in AGENTS.md apply: every store method in both backends, guarded SQL,
  `store_matrix!` tests, timestamped migrations, `scope_id` plus RLS on every new table,
  time computed in Rust, docs in the same change.
- Single replica today. Horizontal scaling (HS 2/9, the Postgres advisory-lock
  `LeaderLease`) is planned and must fit.
- The credential seam already exists. `GithubCredentials` is asked per repo and per
  `TokenPurpose` (`Read`, `Merge`). `ByPurpose(GithubProviders)` and `StaticToken` live in
  `src/delivery/github/credentials.rs`. #257 makes the poller use `ByPurpose`.
- GitHub's secondary rate limits: no more than about 100 concurrent requests, a points
  budget per minute (writes cost 5 points), and about 80 content-creating requests per
  minute. Writes should be serialized per repo.
- Fine-grained PATs have no **Checks** permission (it exists only for Apps), and PATs
  can't be created through any API.

## Approaches considered

| | Approach | Trade-off |
|---|---|---|
| A | Refactor the current poller in place, one stage at a time | Least code, but each step changes live behaviour directly, and the single lock and memory state stay until the last step |
| **B** | **A new engine next to the old one: shadow first, then cut over one action at a time** | Duplicate code for a while, but every cutover comes with evidence. Decisions are pure, so comparing them is cheap |
| C | A webhooks-first rewrite that requires an App | Fastest to the final shape, but drops self-hosters without an App or a public URL, and it's a big-bang switch |

**The owner chose B** (2026-12-09).

## Design

### Overview

```
 triggers ─────► work queue ─────► observer ─────► snapshot store
 (webhook,        (per PR /          (batched         (pr_snapshots,
  reconcile,       per repo,          GraphQL +        per head)
  nudge,           deduped,           REST fallback,        │
  agent event)     leased)            bounded)              ▼
                                                        decider (pure)
                                                            │ actions
                                                            ▼
                                       outcomes ◄──── executor (per repo,
                                     (engine_actions)  serialized, right
                                                       credential)
```

Each box is its own module behind a trait. The old poller keeps running until cutover,
and during shadow both feed the same comparison.

### 0. The forge abstraction (G9)

The engine never sees GitHub types. Everything a rule reads or does goes through a neutral
model and an adapter.

- **Repo identity:** `ForgeRepo { forge, host, path }`, for example
  `{github, github.com, reyemtech/axle}` or `{gitlab, gitlab.example.com, group/sub/app}`.
  Project keys already look like `host/path`. The forge kind is a project setting,
  defaulting to `github` for `github.com`.
- **The neutral model,** stored in `pr_snapshots`:
  - `ChangeRequest`: number or iid, state (open, merged or closed), draft, title, author,
    source and target branch, head and base SHA, mergeable and the forge's merge state
    mapped to a neutral enum (`clean`, `behind`, `conflict`, `blocked`, `unknown`), commits
    with authors, changed files with counts, and a patch hash.
  - `Checks`: a rollup (`passing`, `pending`, `failing`, `none`) plus each check's name,
    source app, state and URL. GitHub check runs and statuses, GitLab pipelines and
    Forgejo/Gitea commit statuses all map here.
  - `Reviews`: each reviewer's latest verdict (`approved`, `changes_requested`,
    `commented`) on a head, and their identity (bot or user, access level).
  - `Threads`: discussion threads with resolved and outdated flags and their first comment,
    plus findings parsed from them (the P0–P3 badges are reviewer-specific; see below).
  - `Conversation`: comments since a cursor, for review-request receipts.
  - `Releases` and `Deployments`: neutral release and deployment records.
- **The adapter trait** (`Forge`):
  - `observe_repo(repo) -> Vec<ChangeRequest snapshot>`, the batched read;
  - `observe_one(repo, number)`;
  - `releases(repo, since)` and `deployments(repo, since)`;
  - `perform(action) -> Outcome` for the neutral actions: comment, retarget, merge
    (method, expected head), set status, update branch, enable auto-merge;
  - `capabilities()`: which actions and observations the forge supports;
  - `parse_webhook(headers, body) -> Vec<WorkItem>`;
  - credential resolution through a per-forge provider (GitHub: App or PAT; GitLab: group,
    project or personal token; Bitbucket: app password or workspace token; Forgejo: token).
- **Capabilities, not assumptions.** A rule that needs something a forge lacks (a merge
  queue, native auto-merge, thread resolution) returns `Skip { reason: "forge X has no Y" }`.
  It never fails silently and never reaches for forge-specific code.
- **Review services are a separate seam.** Codex's `@codex review` trigger, its receipts
  and its P-badges are one `ReviewService` adapter (how to request a round, how to recognise
  its rounds and findings, its bot identity). CodeRabbit, Copilot or a local reviewer can
  be added the same way, on any forge that service supports.
- **Only the GitHub adapter is built now.** The trait is checked on paper against GitLab
  (merge requests, pipelines, discussions, approvals), Forgejo/Gitea (a GitHub-like API,
  commit statuses) and Bitbucket (pull requests, build statuses, tasks), so the neutral
  model doesn't bake in a GitHub-only concept. The mapping table is in an appendix the
  builder writes.

### 1. Triggers and the work queue

- **The work unit** is `observe(repo, pr)` or `observe_repo(repo)`, which covers the list,
  releases and deployments. They go into a store-backed queue (`engine_work`, scoped). It
  dedupes on (scope, repo, pr). `not_before` is used for backoff, and claims are leased so
  several workers can share the queue later (G8).
- **Webhooks:** `POST /v1/forge/{forge}/webhook` checks the App's or repo webhook's signature
  (`X-Hub-Signature-256`) and maps events to work:
  - `pull_request`, `pull_request_review`, `pull_request_review_comment`,
    `pull_request_review_thread` and `issue_comment` on a PR → observe that PR;
  - `check_suite`, `check_run` and `status` → observe the PRs whose head matches;
  - `push` to a PR branch or the default branch → observe the affected PRs (stack
    detection);
  - `release`, `deployment_status` and `create` (tag) → observe the repo's release side;
  - `installation` and `installation_repositories` → refresh the installation record.

  The webhook only enqueues work. It never decides anything.
- **Reconcile:** a slow timer enqueues every in-flight PR, and each repo with tasks waiting
  for later stages. The default is 10 min with webhooks configured and 90 s without them;
  it is configurable. This is the safety net for missed events, and the whole mechanism for
  PAT-only installs.
- **Nudge:** **Recheck now** and UI merges enqueue straight away, as today.
- **Agent events:** a task's PR being reported, `task_complete` and a thread resolved
  through Axle enqueue that PR's work.

### 2. Observer

- **Per repo, one GraphQL query** reads the open in-flight PRs, page by page: state, draft,
  head and base refs and OIDs, mergeable and `mergeStateStatus`, author, the last N commits
  with their authors, `statusCheckRollup` (check runs plus statuses, with app slugs), the
  latest reviews, review threads (resolved, outdated, first comment), conversation comments
  since a cursor, and changed-file paths with additions and deletions.
- **REST** is used only where GraphQL can't help: file patches for the patch hash (only when
  the head moved), compares for releases, deployment statuses, and the merge-commit parent
  count.
- **Concurrency** uses one semaphore per credential (start at 4) and one in-flight write per
  repo. It honours `retry-after` and `x-ratelimit-reset`, and reads GraphQL `rateLimit`
  costs and errors. A GraphQL error is logged and recorded as an observe failure, never
  dropped.
- **Errors are classified per repo:**
  - a permission 403 gets "missing permission X" (from `x-accepted-github-permissions`) and
    stops that repo only;
  - a real secondary limit gets a backoff on that credential only;
  - a 401 marks the credential invalid.
- **Output:** a normalized `PrSnapshot`, written to `pr_snapshots` (scoped; one current row
  per PR plus the head it was taken at). The patch hash is computed here and stored with
  the snapshot, so it's never kept only in memory.

### 3. Snapshot store

- `pr_snapshots` holds the latest normalized snapshot per PR (JSON plus indexed columns:
  head, state, CI word, mergeable), the time it was taken and the credential used.
- `engine_marks` holds what GitHub can't tell us, keyed by (PR, head, rule): "review round
  requested at T", "retarget sent", "cap note posted", "completed task". It replaces
  today's `ReviewMark` columns spread over `task_prs`.
- **Rule:** a mark records that Axle **acted**. It never stands in for GitHub's current
  state. For example, "a request is pending" is worked out from the snapshot (a request
  comment newer than Codex's last round, **on this head**), not from a stored flag. A mark
  older than its rule's timeout (for example a review request with no answer after 30 min)
  lets the rule act again and records why.

### 4. Decider

- `decide(snapshot, task, marks, settings) -> Vec<Decision>` is pure and runs per PR.
  Stack-level rules take every PR of the task.
- **A `Decision`** is an `Action` (with an idempotency key) or a `Skip { rule, reason }`.
  Every applicable rule returns one of the two on every run. Rules that cannot apply under
  the project's configured stages are not evaluated and do not produce decisions; the
  Engine page lists these unavailable stage rules per project.
- **Rules**, one module each, ported from today's behaviour:
  - link the PR to its task;
  - CI changed → note and wake;
  - new findings → note and wake;
  - review round → request, cap, or carry forward;
  - stack: parent merged → retarget;
  - stack: parent rewritten → restack note;
  - conflict → note;
  - auto-complete and reopen;
  - stage advance (merged, released, deployed).

  Later rules (auto-merge, the local reviewer) plug in the same way.
- **The review-round rule** no longer requires the task to be `claimed`. It runs for any
  in-flight task whose PR is open (G3). "Pending" is per head with a timeout. Codex not
  reviewing round 1 is a recorded skip with a note, not a silent nothing.

### 5. Executor

- **Per repo, one action at a time.** It takes the credential for (repo, purpose) from the
  credential layer, performs the action, and writes an `engine_actions` row: decision,
  idempotency key, outcome (`done`, `failed` with the error class, `skipped` with a reason)
  and timing.
- **Idempotent:** an action whose key already has a `done` row is not sent again. A failed
  one retries with backoff, up to a cap, then raises a note to the owner.
- **Agent-facing effects** (notes, wakes) go through the existing `DeliveryService`. GitHub
  writes go through `GithubClient` with the purpose-matched credential.
- **During shadow** the executor runs in record-only mode: it writes `engine_actions` with
  `mode = shadow` and sends nothing.

### 6. Credentials

- **Providers behind `GithubCredentials`**, resolved per (scope, repo, purpose):
  1. **GitHub App installation token.** It applies when an installation covers the repo.
     The token is minted from the App's private key, cached until shortly before its 1 h
     expiry, and used for both read and write.
  2. **A stored PAT** (encrypted in the DB, per scope, purpose `read` or `merge`).
  3. **The env PATs** `AXL_GITHUB_TOKEN` and `AXL_GITHUB_MERGE_TOKEN`, the self-hosted
     fallback.

  There is **no silent fallback within an action.** If the App lacks a permission, the
  action fails with "App missing Pull requests: write on owner/repo" rather than retrying
  with a PAT.
- **What is stored where:**
  - The App ID, private key and webhook secret come from env, or from an encrypted
    `forge_credentials` row of kind `app` (see call 3 below). For HivePipe that's one App
    for the whole service, in operator config.
  - `forge_accounts` (scoped, **not secret**): installation id, account, the
    repository list or "all", permissions and events, refreshed from webhooks and the API.
  - `forge_credentials` (scoped, **encrypted**): kind (`pat`), purpose, ciphertext, nonce,
    `key_id`, last 4 characters, verified permissions, expiry, last used, status.
    - Encryption is AES-256-GCM with a key from `AXL_SECRETS_KEY` (env, Vault or KMS) and a
      `key_id` for rotation.
    - **Without a key configured, storing a credential is refused.**
    - Write-only: no API returns the secret.
    - RLS per scope, and purged with the scope.
    - `axl move` and archives carry ciphertext only; restoring under a different key asks
      for the token again.
- **The bot identity** comes from the App (or the PAT's user). It feeds the review rules'
  "who counts as a reviewer" (the author exclusion) automatically.

### 7. Onboarding CLI

- **`axl github app create [--org ORG]`:**
  1. starts a localhost callback;
  2. opens GitHub's App manifest flow with Axle's permissions, webhook URL and events
     pre-filled;
  3. the owner clicks **Create**;
  4. GitHub redirects with a code, which the CLI exchanges (`POST
     /app-manifests/{code}/conversions`) for the App ID, private key and webhook secret;
  5. the CLI then either sends them to the server's admin endpoint (stored as deployment
     secrets when the server has a secrets key), or prints them for the operator's own
     secret store (Vault, Kubernetes);
  6. finally it opens the App's **Install** page.

  The App's permissions:
  - Metadata read;
  - Contents read and write;
  - Pull requests read and write;
  - Checks read;
  - Commit statuses read and write (for a future `axle/gate`);
  - Deployments read;
  - Workflows read and write, only when the operator opts in.
- **`axl github token [--merge]`:** opens GitHub's fine-grained token template URL with the
  name, description and permissions pre-filled. The owner clicks **Generate** and pastes the
  token into a hidden prompt. The CLI checks it against each project repo (which reads
  succeed, and which permission a refused write names) and stores it encrypted on the
  server, or prints it.
- **`axl github status`:** per repo, which credential is used, its permissions, rate-limit
  state, webhook health and the last observe.

### 8. Shadow mode and cutover

- **Shadow:** the new engine runs every rule in record-only mode. For each PR and head, a
  comparator matches the engine's decisions against what the old poller did (its task
  events, marks and GitHub writes) within a time window. The result goes to a
  `engine_shadow_diffs` table and a UI page: matches, engine-only, old-only, each with both
  sides' reasons.
- **Cutover is per rule, through a setting** (`delivery.engine_rules`, owner-only). When a
  rule is switched to the engine, the old poller skips that action. The suggested order,
  lowest risk first:
  1. CI and findings notes;
  2. review-round requests (fixes the bugs found this week);
  3. stack retarget and restack;
  4. conflicts;
  5. auto-complete and reopen;
  6. stage advance;
  7. releases and deployments.
- **Done** when every rule runs on the engine and the shadow diffs show no unexplained
  old-only actions for a week. Then the old poller's code is removed.

### 9. Observability

- Every decision, skip and action is in `engine_actions` and `engine_shadow_diffs`, and
  can be filtered by repo, PR, rule and outcome.
- On the task page, each PR shows "What Axle did and why": the latest decision per rule.
- `/v1/metrics` and the health banner add queue depth, observe latency, request use per
  credential, webhook delivery health, and failures by class.

#### The Engine page (owner, 2026-12-09)

One top-bar tab, **Engine** (`/ui/engine`, after Metrics), with three tabs of its own. Each
shows only the viewing `AppState`'s scope: the UI is served per scope, the page reads that
scope's store, and the in-memory part comes from that scope's engine.

- **Health** (built in **DE 1b**, right after step 1, so shadow mode is visible from day
  one): whether the engine runs and why not, the reconcile interval with the last and next
  reconcile, the work queue (queued, leased, retrying, lease expired: repo or PR, attempts,
  `not_before`, the last error class and message), one row per repo (last observe: when,
  how long, PRs read, truncated; snapshots stored), failures by class over 1 h, 24 h or 7 d,
  and each credential's budget use (spent and reserved against the share in the current
  window).
  - Persisted: the queue (`engine_work`), snapshots (`pr_snapshots`) and a new
    `engine_observations` log, one row per finished work item (when, how long, outcome,
    error class, PRs read, truncated), pruned with `AXL_ENGINE_LOG_RETENTION_DAYS`. Per-repo
    and failure figures come from it, so they survive a restart and read the same on every
    replica later (HS).
  - In memory, per process: whether this process runs the engine, its start time, the last
    reconcile, and the credential budget counters. They describe the process (its own
    transport and timer), not shared work; under HS each replica shows its own, labelled
    "this server".
  - It refreshes on an `engine` hint on `/ui/live` (one `EngineActivity` bus event per
    engine tick that did anything) and every 30 s.
- **Activity** (DE 3/8, with the decider and executor): `engine_actions`, filtered by repo,
  PR, rule, decision and outcome. "What Axle did and why" on the task page reads the same
  rows.
- **Shadow** (DE 3/8, with the comparator): `engine_shadow_diffs`, matches, engine-only and
  old-only, with both sides' reasons.

Until DE 3/8 the page shows only Health, and its tab strip is hidden while it has one tab.

### 10. Scale path

- **Now:** one engine in the server process. The queue claims are leased but uncontended.
- **Several replicas (HS):** each replica runs workers that claim from `engine_work`.
  Per-repo write serialization uses a per-repo lease, and webhooks land on any replica. The
  HS 2/9 `LeaderLease` is needed only for the reconcile timer.
- **HivePipe:** the same code. Tenants are scopes, the App is one deployment-wide App, and
  each tenant's repos come from its installations.

## Delivery plan (one PR each, in order; details go in the implementation plan)

1. **The engine skeleton:**
   - `engine_work`, `pr_snapshots`, `engine_marks`, `engine_actions` (migrations, both
     backends);
   - the triggers module (reconcile and nudge), the observer (batched GraphQL plus REST
     fallback, bounded concurrency, error classes), and the snapshot write;
   - shadow mode with no rules. It reads but does nothing else.
2. **The decider and executor framework,** plus the comparator, `engine_shadow_diffs` and
   the shadow page. The first rules run in shadow: CI notes, findings notes and review
   rounds.
3. **The remaining rules, in shadow:** stack, conflict, auto-complete and reopen, stage
   advance, releases and deployments.
4. **The credentials layer:**
   - App installation tokens;
   - `forge_accounts`;
   - encrypted `forge_credentials` with `AXL_SECRETS_KEY`;
   - per-repo resolution and the permission-error classes.
5. **Webhooks:** the endpoint, signature check, event → work mapping, and webhook health.
6. **The onboarding CLI:** `axl github app create`, `axl github token`, `axl github status`.
7. **Cutover:** the `delivery.engine_rules` setting, and per-rule switching in the old
   poller.
8. **Removal** of the old poller once every rule is on the engine.

Steps 4–6 can run in parallel with 2–3 after step 1.

## Calls made after the builder review

These answer the builder review's questions. Each is marked *(my call)* for the owner to
check; the owner can override any of them.

1. **Queue and scopes** *(my call)*. `engine_work` is scoped, like every table, and one
   engine runs per scope, the same pattern `cycle_once(cap)` already uses for embedders.
   HivePipe runs one engine per tenant scope with a shared per-credential budget.
   - **Webhooks** land on one URL. A deployment-level router maps (forge, repo) to the scopes
     whose projects use that repo and enqueues into each scope; a repo in several scopes
     gets one item per scope. For a single-scope server that is just "this scope".
   - **The router's index** belongs to the embedder layer (or is rebuilt from projects at
     start), not to a new unscoped data table.
2. **Binding an App installation to a scope** *(my call)*.
   - **Hosted:** the App's install link carries a signed, short-lived `state` naming the
     scope, and the server's install callback binds installation to scope only when the
     signature checks out. An installation event without a valid binding stays unbound and
     is shown to the operator.
   - **Single-scope self-hosted:** installations bind to the one scope automatically.
3. **App secrets** (owner, 2026-12-09: option B). The App ID, private key and webhook
   secret can be stored **in Axle's DB, encrypted** with `AXL_SECRETS_KEY`, as a
   `forge_credentials` row of kind `app` in the server's scope, so self-hosted setup is one
   command (`axl github app create` sends them to the server, which reloads without a
   restart). Env vars (`AXL_GITHUB_APP_ID`, `AXL_GITHUB_APP_PRIVATE_KEY`,
   `AXL_GITHUB_WEBHOOK_SECRET`) override the stored row when set. HivePipe keeps its single
   shared App in operator config. "Vault or KMS" means the operator injects env vars from
   them; Axle calls no Vault or KMS API.
4. **Shadow comparison** *(my call)*. The old poller isn't instrumented. It's compared by
   what it **did** (task events, marks, GitHub writes). The engine side must always carry a
   reason, for actions and skips alike. Every engine-only or old-only difference is shown
   with the engine's reason, and is either explained or turned into a fix. The anti-goal
   becomes: "a comparison that hides a difference", not "both skipped silently".
5. **Shadow budget and order** *(my call)*. Until credentials land, shadow mode reads with
   the existing read token, at the reconcile interval only (10 min), capped at 20% of the
   remaining budget. Credentials move up to **step 2**, so the engine reads with the App
   (its own rate limits) for most of the shadow period.
6. **Existing marks** *(my call)*. Rules first prove "already done" from GitHub itself:
   - a review request: Axle's marker comment exists on that head;
   - a retarget: the base already equals the target;
   - a cap note: the cap marker comment exists.

   Step 7 backfills whatever can't be read back (for example completed-task markers) from
   today's `task_prs` columns into `engine_marks` before each rule is switched.
7. **`engine_actions` growth** *(my call)*. It's an operational log, not task history. One
   row per (PR, head, rule, decision): a repeated identical decision only updates
   `last_seen_at` and a count. A change of decision makes a new row. Rows older than
   `AXL_ENGINE_LOG_RETENTION_DAYS` (default 30) are pruned hourly, like the wake log and the
   outbox. Task events and notes stay append-only.
8. **App versus merge token for writes** *(my call)*. Bot identity per tenant (owner's
   decision), so an App that covers a repo does every write, merges included. A per-repo
   override, `delivery.write_credential = app | pat`, keeps the PAT for repos whose
   rulesets only let named people merge. Merges then appear as the PAT's user. A merge
   refused by a ruleset is reported with that reason, never retried with another
   credential.

9. **Forge-neutral names and keys from step 1** *(my call)*. Shipped migrations can't be
   renamed, so every new table, column and route is forge-neutral from the first PR:
   - **Tables:** `engine_work`, `pr_snapshots`, `engine_marks` and `engine_actions` are
     keyed by `(scope, forge, host, repo_path, number)`. Installations and credentials are
     `forge_accounts` (an App installation, a GitLab group or a Bitbucket workspace, bound
     to a scope) and `forge_credentials` (encrypted).
   - **Routes and names:** the webhook route is `/v1/forge/{forge}/webhook`. Settings use
     the `delivery.*` names.
   - **Hosts:** credentials and API clients resolve per (forge, host), so a GitHub
     Enterprise host next to github.com is allowed by the model. Only github.com and the
     existing `AXL_GITHUB_API_URL` host are wired up now.
   - **Repo types:** `RepoRef` stays inside the GitHub adapter, translated at its boundary.
     The engine uses `ForgeRepo`. Project-key parsing doesn't change in this project.
10. **The §0 model and trait are indicative, not closed** *(my call)*. The builder extends
    them where a ported rule needs it, keeping them forge-neutral. Known additions:
    - `ChangeRequest`: merge commit SHA, merged-at time and the merge method (merge commit,
      squash or rebase, from the merge commit's parent count on GitHub);
    - a trait method `contains(repo, commit, ref) -> bool | unknown`, for release and
      deploy detection;
    - a `required` flag on each check;
    - a sixth merge state, `unstable` (mergeable, but optional checks failing).
    - **Webhooks:** each adapter parses to neutral hints (observe PR N, observe head SHA X,
      observe branch B, observe repo releases), and the engine resolves heads and branches
      to PRs from the snapshots. The adapter verifies signatures with its forge's own scheme
      and secret, through the credentials layer; it never touches the store.

**Revised delivery order** (replaces the list above):
1. The engine skeleton and shadow reading;
   - **1b.** The Engine page with its Health tab (`engine_observations`, the in-memory
     runtime status, `/ui/engine`; see §9). Stacked on step 1;
2. credentials (App and encrypted PATs);
3. the decider and executor framework, the comparator, and the first rules in shadow;
4. the remaining rules in shadow;
5. webhooks;
6. the onboarding CLI;
7. cutover (with the marks backfill);
8. removal of the old poller.

Steps 5–6 can run in parallel with 3–4.

## Built in DE 4/8 (notes)

- **An open rule set** (owner, 2026-12-09): rules implement a `Rule` trait and run from an
  ordered `RuleRegistry` (unique ids; `RuleRegistry::builtin()` holds the nine built-in
  rules); custom actions are `ActionKind::Custom` performed by a registered `ActionHandler`;
  `AppState::with_engine_rules` and `with_action_handlers` attach an embedder's. A rule with
  no old-poller counterpart is engine-only, "no legacy rule".
- **Snapshot extensions** (owner, 2026-12-09): an `ObserverExtension` attaches an embedder's
  facts to each snapshot (`PrSnapshot::extra`, read with `extra::<T>(key)`), isolated by a
  per-call timeout; `AppState::with_observer_extensions`. No migration: snapshots are JSON.
- **Satisfied decisions:** a rule whose condition holds but whose effect is already there
  records a skip marked `satisfied`, which matches the old poller's action. Release facts
  live on the merged PR's snapshot (`PrSnapshot::delivery`); the plan lists the other calls
  (`docs/superpowers/plans/2026-12-09-delivery-engine-4-rules.md`).

## Built in DE 7/8 (notes)

- **One owner lookup** (`delivery::engine::owners::Cutover`) resolves `delivery.engine_rules`
  (per project; `poller`, `shadow` or `engine` per rule), the kill switch
  `AXL_ENGINE_RULES_FORCE_POLLER` and whether the engine runs; the old poller and the engine
  both ask it. A built-in rule in `shadow` stays on the poller; an embedder's rule defaults
  to `shadow`.
- **Send ledger** `engine_sends` (scoped, unique per action idempotency key, which carries the task for task-scoped actions): claim in
  one guarded write, perform, finish; a stale claim is taken over with the lost attempt's
  claim time so the effect is checked first; backoff 1 min doubling to 1 h, 6 attempts.
- **Switch grace:** the engine records a rule for two poller intervals (at least 2 min)
  after it moves to the engine, then backfills (review marks into `engine_marks`, and
  `sent` ledger rows for what the poller already did) before acting.
- The plan lists the calls (`docs/superpowers/plans/2026-12-09-delivery-engine-7-cutover.md`).

## Built in DE 8/8 (notes)

- **The old poller is removed;** the engine runs whenever a GitHub credential is configured
  (`AXL_ENGINE_SHADOW`, `AXL_ENGINE_RULES_FORCE_POLLER` and `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`
  are no longer read). Every built-in rule is on the engine; `delivery.engine_rules` only
  moves an embedder's rule from `shadow` to `engine`.
- **The projector** (`delivery::engine::project`) writes Axle's own rows from each stored
  snapshot (PR state, conflict episodes, CI, file reservations, review state, rounds and
  findings, stack parents, the fallback match, source health) and the two notes that need the
  row's previous state (restack after a force-push; GitHub retargeted a stacked PR).
- **Releases and deployments** go through the signal service (`apply_release`,
  `apply_deploy`), so versions record their tasks and deploy-by-version keeps working.
- The plan has the full duty inventory and the test map
  (`docs/superpowers/plans/2026-12-09-delivery-engine-8-remove-poller.md`).

## Left to the builder

- The exact GraphQL query shape, page sizes and the point-cost budget.
- The JSON schema of `PrSnapshot` and which fields get indexed columns.
- The comparator's matching window and its equivalence rules per action type.
- Whether the observer keeps ETags for its REST fallbacks.
- Module layout under `src/delivery/engine/`.

## Open questions for the owner

None. The builder review's questions are answered above, as the owner's decision (App secrets) and as calls marked *(my call)*.
