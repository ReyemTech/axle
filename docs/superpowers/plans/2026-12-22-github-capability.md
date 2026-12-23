# axl-0cab429a: one GitHub capability check

Design: `docs/superpowers/specs/2026-12-22-github-capability-design.md`. Approved as option 1
(one PR, all surfaces routed; an `Unknown` write verdict saves with a note). Read from
`origin/main` at `16d673ceb` (after #717); line numbers are from that commit.

As built, differences from this plan: `Verdict::Missing` carries `cause` as well as `what`
and `fix`, and `Unknown` carries `what`; `X-OAuth-Scopes` is not read (GitHub's docs do not
settle it), so a role never proves `Allowed`; the token check records what it probed
(`RepoCheck.checked`) and gains Issues read and write probes; `ObserveError`'s text and the
review-reply fallback (reached only for the App) are unchanged.

## 1. What #717 shipped (verified by reading)

- `CredentialResolver::app_grants(repo, purpose) -> Result<Option<(String, Value)>, CredentialError>`
  (`src/delivery/github/resolver.rs:466`): the covering installation's account and stored
  grants; `None` when the App tier is skipped. No GitHub call. It wraps the private
  `app_tier` (`:481`).
- `GithubClient::probe_issue_write_access` (`src/delivery/github/client.rs:997`): one
  `GET /repos/{repo}` with the write credential; `triage|push|maintain|admin` is `true`.
- `ui/task_sources.rs::probe` (`:198-236`) picks between the two by credential kind and
  writes three hand-made sentences.

So #717 is the first per-kind check, written inline in a UI handler. This task moves that
shape into one place and points every other check at it.

## 2. Inventory of permission checks (all verified by reading unless marked)

### A. Judged before a request (the three ways)

| # | Where | How it judges today |
|---|---|---|
| 1 | `src/ui/task_sources.rs:198-236` `probe` | Read: live `GET /issues`. Write: App by `granted["issues"] == "write"` (exact string, not a rank), token by collaborator role |
| 2 | `src/delivery/github/client.rs:982` `probe_issue_access`, `:997` `probe_issue_write_access` | Live probes; the role one reads `permissions.{triage,push,maintain,admin}` |
| 3 | `src/service/forge_status.rs:160-203` `lane_missing`, `:205-216` `lane` | App: `missing_from_grants(account.permissions, READ/MERGE_PERMISSIONS)`. Stored token: the stored `RepoCheck` (`missing`, `unverified`, `error`). Env/Static: `None` ("unknown") |
| 4 | `src/shared/github_permissions.rs:131` `rank`, `:142` `missing_from_grants` | Rank compare on a JSON grants object, answers in words |
| 5 | `src/shared/github_app_sync.rs:136` `rank` (a second copy), `:145` `missing_permissions`, `:206` in `diff` | Rank compare on a `BTreeMap`, answers `MissingPermission{name,wanted,current}` |
| 6 | `src/service/github_app_sync.rs:107-123` | Live installation permissions from GitHub against the manifest (the App checklist's data); drops `organization_*` for personal installations |
| 7 | `src/delivery/github/verify.rs:147-260` `TokenVerifier::check` | Live probes per permission for a token being stored; 403 = missing, 404/422 = unverified. Result is stored as `permissions.repos` |
| 8 | `src/delivery/github/client.rs:2118` `can_merge` | Only "a write credential exists"; callers `client.rs:1789,1820`, `service/delivery/merge.rs:412,550`, `service/delivery/auto_merge.rs:264` |
| 9 | `src/delivery/engine/rules.rs:524` `write_key` | Not a permission check: only the write credential's key. Listed because the task names the file; leave it |

### B. Judged after GitHub refused (engine refusals and their words)

| # | Where | Text today |
|---|---|---|
| 10 | `src/delivery/engine/github/transport.rs:1099-1103` (REST 403), `:1128-1131` (GraphQL `FORBIDDEN`) | `ObserveError::MissingPermission` from `x-accepted-github-permissions` or the field path |
| 11 | `src/delivery/engine/forge.rs:74-78`, `:112-121` `missing_text` | "App missing Pull requests: read" / "the credential lacks a permission" |
| 12 | `src/delivery/github/client.rs:2103-2108`, `:2290-2299` | `GhError::MissingPullRequestWrite` = "GitHub App cannot write pull requests" |
| 13 | `src/delivery/github/client.rs:2146-2163` `name_refusal` | `MergeRefused::Forbidden` vs `ForbiddenBy{credential}` |
| 14 | `src/service/delivery/merge.rs:196-201` | "give AXL_GITHUB_MERGE_TOKEN the Contents repository permission set to write here." |
| 15 | `src/service/delivery/engine_effects.rs:129`, `:1040-1049` | Stack note: "Give the GitHub App the **Pull requests: write** permission (or use a merge token …)" |
| 16 | `src/delivery/engine/labels.rs:522-525` | "GitHub refused label management; the App needs Issues: write" (says "App" whatever the credential is) |
| 17 | `src/service/review_thread_reply.rs:143` | "The GitHub App lacks Pull requests: write; reply and resolve with your GitHub login." |
| 18 | `src/shared/github_permissions.rs:29` `missing_message` | "App missing X on acme/web". No caller outside its own test (grep) |

### C. Where the answers are shown

| # | Where |
|---|---|
| 19 | `src/cli/github/status.rs:88-100` `missing_text`, `:167-198` "Read lacks / Write lacks" |
| 20 | `src/cli/github/token.rs:80-134` `check_line` |
| 21 | `src/ui/github_credentials.rs:50-75` `RepoLine::from_check`, `:273-289` `stored_check` |
| 22 | `src/ui/github_app.rs:95-105` `permission_row`, `:116-` `app_checklist` (the App checklist) |
| 23 | `src/http/forge_admin.rs:211` (`GET /v1/admin/github/status`), `:313` and `ui/github_credentials.rs:633` (store the token check) |
| 24 | Wire types: `src/shared/forge.rs:14-29` `RepoCheck`, `:118-134` `LaneStatus` |

`TokenPurpose` is named in 12 files, not 11: the task's list plus `src/ui/task_sources.rs`
(added by #717). Most of the 126 uses are plain token resolution in `client.rs`; they stay.

## 3. Design

### Two modules (the `shared/` rule)

`src/shared/` must compile without the `server` feature, and the CLI (`axl github status`,
`axl github token`) renders verdicts. So:

**`src/shared/github_capability.rs`** (pure, no I/O, serde types):

```
enum Capability { MetadataRead, IssuesRead, IssuesWrite, PullsRead, PullsWrite,
                  ContentsRead, ContentsWrite, ChecksRead, StatusesRead, StatusesWrite,
                  DeploymentsRead, ProjectsRead, MergeQueuesRead, WorkflowsWrite }
  fn pair(self) -> (&'static str, &'static str)   // ("issues","write"): GitHub's names
  fn words(self) -> String                        // "Issues: write" via permissions::describe
  fn min_role(self) -> Role                       // pull | triage | push, for role proofs

enum CredentialKind { App, FineGrained, Classic, Token /* kind not known */ }

enum Verdict { Allowed, Missing { what: String, fix: String }, Unknown { why: String } }

fn from_grants(grants: &Value, cap, account, repo) -> Verdict          // App
fn from_token_check(check: Option<&RepoCheck>, kind, cap, repo) -> Verdict  // stored token
fn from_role(role: &RolePermissions, kind, cap, repo) -> Verdict       // live GET /repos
fn refused(kind, credential_words, cap, repo) -> Verdict               // GitHub said 403
fn fix(kind, cap, …) -> String                                         // the one "where to fix" sentence
fn needed(purpose_is_write: bool, kind) -> &'static [Capability]       // replaces the four *_PERMISSIONS lists' use
```

One `rank` lives here. `missing_from_grants` and `missing_permissions` keep their
signatures (the checklist needs `current`) and call it; the copy at
`shared/github_app_sync.rs:136` is deleted. `missing_message` (no caller) is deleted.

**`src/delivery/github/capability.rs`** (server): the lookup.

- A default method on the `GithubCredentials` trait (`credentials.rs:238`), because the
  client and the engine hold `dyn GithubCredentials`:
  `async fn capability(&self, repo, purpose, cap) -> Verdict` with default
  `Unknown { why: "this credential's permissions are not recorded" }`. `ByPurpose`
  delegates; `PurposeTokens`/`StaticToken` keep the default.
- `CredentialResolver` overrides it, with one arm per kind and no GitHub call in any:
  - **App** (`app_tier`): `from_grants`. `app_grants` stays as the thin accessor #717 added.
  - **Stored token** (`pat_tier`): `from_token_check` on `permissions.repos`.
  - **Env token**: `Unknown { why: "AXL_GITHUB_TOKEN is not checked; store it with axl github token to check it" }`.
  - A `CredentialError` (suspended installation, key mismatch, …) becomes
    `Missing { what: <the error>, fix }`: the real cause, not a permission guess.
- `GithubClient::capability_probed(repo, purpose, cap)`: the resolver's answer, and only
  when it is `Unknown` for a token, one `GET /repos/{repo}` (`from_role`). This replaces
  `probe_issue_write_access`. Only user-started checks call it (the task-source save).

### What each kind can prove (the "say plainly" part)

| Kind | Proof | Verdicts |
|---|---|---|
| App | Stored installation grants | `Allowed` / `Missing` with "accept the new permissions for the installation on {account}" and the Settings → GitHub pointer. Never `Unknown` |
| Fine-grained token | The stored check: a 403 is `Missing`; a 404/422 is `Unknown` ("GitHub answered 404 to the probe; it does not say whether the permission is missing"). A live role below the capability's `min_role` is `Missing`. A sufficient role is still `Unknown`: the role is the user's, the token's own permission is not readable. `ChecksRead` is `Missing` with "a fine-grained token cannot hold Checks; Axle reads checks through GraphQL" and is not in `needed()` |
| Classic PAT | Role plus the `repo` scope from `x-oauth-scopes` proves `Allowed`/`Missing` with a live call. Without one: `Unknown` |
| Env / static | `Unknown` unless probed |

Token kind comes from the prefix (`github_pat_` fine-grained, `ghp_` classic) at check
time and is kept in the stored `permissions` JSON beside `repos` (`TokenCheck::stored_json`,
`shared/forge.rs:173`). No migration, no store method.

### Routing (each inventory row)

| Row | Change |
|---|---|
| 1, 2 | `probe` keeps the live `GET /issues` read (it also finds "Issues are off") and asks `capability_probed(repo, Merge, IssuesWrite)`. `Missing` refuses the save with `what` + `fix`; `Unknown` saves and shows `why` as a note. `probe_issue_write_access` is removed |
| 3 | `lane_missing` is deleted; `lane` maps `needed(purpose, kind)` through `capability` into `LaneStatus` (`missing`, `unverified`, `error` filled as now, plus a new `fix: Option<String>` with `#[serde(default)]`, so an older CLI still parses it) |
| 4, 5, 6 | One `rank`; the checklist's `MissingPermission` rows come from the same compare. Output unchanged |
| 7 | `TokenVerifier` keeps its probes; it records the token kind. Its probe list is built from `needed()` so it cannot drift from status |
| 8 | Unchanged (see "Not doing") |
| 10-17 | Each refusal builds its sentence with `refused(kind, credential, cap, repo)`. `ObserveError::MissingPermission`, `MergeRefused::ForbiddenBy` and `StackError::Forbidden` keep their variants and `class()` words; only the text and the fix sentence change. `labels.rs:522` and `review_thread_reply.rs:143` stop saying "App" for a token |
| 19-21 | Render `Verdict` words; `status` prints the fix line under a lane that lacks something |
| 22 | Rows unchanged; `permission_row` reads the label from `Capability::words` where the name is one Axle asks for |

### Not doing (named so the owner can object)

- No new pre-flight gate on merges (`can_merge` stays "a credential exists"). Stored grants
  can be minutes stale; refusing a merge GitHub would accept is worse than one 403.
- No new store method, column or migration.
- No change to which credential is chosen, or to `rules.rs::write_key`.

## 4. Options

1. `One PR: shared verdicts + resolver lookup, all five surfaces routed` **(recommended)**
2. `One PR, pre-checks only: save, status, checklist, CLI; 403 texts stay`
3. `Two stacked PRs: core + save/status first, then engine refusals + CLI`

Why 1: the owner wants few PRs, the refusal texts (rows 14-17) are where the wrong cause
is named today, and the change is text-only there. 2 leaves "the App needs Issues: write"
said to token users. 3 only helps if review size is a problem; the split point would be
after the status lane.

Owner decision inside option 1: an `Unknown` write verdict **saves with a note**
(proposed) or **refuses the save**. #717 saves when the role is enough, so "saves with a
note" keeps today's behaviour for tokens.

## 5. Paths, tests, docs, size

New: `src/shared/github_capability.rs`, `src/delivery/github/capability.rs`.

Edited: `src/shared/{mod,forge,github_permissions,github_app_sync}.rs`,
`src/delivery/github/{mod,credentials,resolver,client,verify}.rs`,
`src/delivery/engine/{forge,labels}.rs`, `src/delivery/engine/github/transport.rs`,
`src/service/{forge_status,forge_credentials,github_app_sync,review_thread_reply}.rs`,
`src/service/delivery/{merge,engine_effects}.rs`, `src/http/forge_admin.rs`,
`src/ui/{task_sources,github_credentials,github_app}.rs`,
`src/cli/github/{status,token}.rs`.

`paths` globs for the claim: `src/shared/github_*.rs`, `src/shared/forge.rs`,
`src/delivery/github/**`, `src/delivery/engine/{forge,labels}.rs`,
`src/delivery/engine/github/transport.rs`, `src/service/forge_*.rs`,
`src/service/github_app_sync.rs`, `src/service/delivery/{merge,engine_effects}.rs`,
`src/ui/{task_sources,github_credentials,github_app}.rs`, `src/cli/github/**`.
`client.rs` is a hot file; expect a `same_region` overlap note.

Tests (existing files, no new area line needed):
- unit tests in `shared/github_capability.rs`: the kind × capability table, one `rank`;
- `tests/github_resolver.rs`: App answers with zero requests to the fake GitHub; stored
  token from its check; env token `Unknown`; a suspended installation is `Missing` with
  the error as cause;
- `tests/forge_status.rs`: lanes equal to today's for App and stored token, plus `fix`;
- `tests/github_task_sources.rs` and `tests/ui/projects.rs`: save texts (the three #717
  specs in `.axle/specs/` assert the old sentences: update the tests, keep the spec names);
- `tests/cli_github.rs`: status prints the fix line; an old-shape JSON still parses;
- `tests/github_verify.rs`: kind recorded; probe list equals `needed()`.

Docs: `docs/delivery.md` "GitHub credentials" (`:649`, the "App missing Pull requests:
write on acme/web" example at `:669`), "The token"/"The merge token" (`:593`, `:615`: what
a fine-grained and a classic token can prove), `:790-795` (token check and status);
`docs/cli.md:1020-1040` (`axl github token`, `axl github status` sample output);
`docs/web-ui.md:758` and the task-source form text. Per AGENTS.md a change this size also
gets `docs/superpowers/specs/2026-12-22-github-capability-design.md` and a plan under
`docs/superpowers/plans/`; this file is their source.

Size: about 25 files, roughly 700-900 changed lines including about 300 of tests. One PR.
No migration, no chart or env change (nothing for iac).

## 6. Executable specs (`.axle/specs/axl-0cab429a.toml`, each `expect = "fail"` first)

```toml
[[spec]]
name = "capability-table-per-kind"
run = "cargo nextest run --no-tests=fail -E 'test(/github_capability::tests::/)'"

[[spec]]
name = "app-capability-makes-no-github-call"
run = "cargo nextest run --no-tests=fail -E 'binary(delivery) & test(/^github_resolver::capability_/)'"

[[spec]]
name = "status-lanes-come-from-capability"
run = "cargo nextest run --no-tests=fail -E 'binary(delivery) & test(/^forge_status::capability_/)'"

[[spec]]
name = "cli-status-names-where-to-fix"
run = "cargo nextest run --no-tests=fail -E 'binary(cli) & test(/^cli_github::status_names_where_to_fix/)'"
```

The test names are proposed; none exists yet, so each filter fails today with
`--no-tests=fail`.

## 7. Commit type

`fix:` (as #717): the visible change is error and status text that now names the real
cause. It starts a release. Not `feat!`: the status JSON only gains an optional field.

## 8. Verified / not verified

Verified (read on `origin/main` `16d673ceb`): every file:line in section 2; #717's diff
stat and the three functions it added; the two `rank` copies; `missing_message` has no
caller outside its test; `delivery::github::permissions` and `app_sync` are re-exports of
`shared`; test files and their area binaries (`delivery`, `cli`, `ui`); the spec file
format in `.axle/specs/`.

Not verified:
- GitHub behaviour: that `GET /repos` `permissions` shows the user's role for a
  fine-grained token (not the token's own permissions), and that `x-oauth-scopes` is
  present only for classic tokens. The fine-grained and classic rows of section 3 rest on
  both. Check against GitHub's docs or a real token before building `from_role`.
- Nothing was compiled or run. Size is an estimate.
- Which existing tests assert the sentences that change (only the #717 spec names were
  seen, not their assertions).
- The templates that render the task-source note and the status lanes were not opened; an
  `Unknown` note on the save form may need a template line and a `DESIGN.md` check.
- Embedders: a new default method on the public `GithubCredentials` trait is additive, but
  `src/embed/` was not read.
