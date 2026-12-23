# One GitHub capability check (axl-0cab429a)

## Problem

Axle judged "may this credential do X on this repository?" in several places, each its own
way: the task-source save (#717) inline in a UI handler, `axl github status` by the App's
grants or a stored token's check, the App checklist with a second copy of the level rank,
and the refusal notes after a 403 with fixed text that said "the App needs …" whatever the
credential was. Each answered for one kind of credential and named the fix differently.

## Design

Two modules, split by the `shared/` rule (the CLI renders verdicts, so the types compile
without the `server` feature):

- `src/shared/github_capability.rs` (pure): `Capability` (GitHub's permission and level),
  `CredentialKind` (`App`, `FineGrained`, `Classic`, `Token`), `Verdict` (`Allowed`,
  `Missing { what, cause, fix }`, `Unknown { what, why }`), the one `rank`, `needed(write,
  kind)` (built from the existing permission lists, so their order and the token sets
  without Checks stay), and the judges: `from_grants` (App), `from_token_check` (stored
  token), `from_role` (a token's live role), `refused` and `fix` (the one "where to fix"
  sentence per kind), and `lane` (a status lane from verdicts).
- `src/delivery/github/capability.rs` (server): `GithubCredentials::capabilities`, a
  default trait method (every verdict `Unknown`) that `ByPurpose` delegates and
  `CredentialResolver` overrides with one arm per kind and no GitHub call: the App by its
  installation's stored grants, a stored token by its stored check and recorded kind, an
  env token `Unknown` ("store it with axl github token to check it"). A `CredentialError`
  (suspended installation, key mismatch) is returned as the error, not guessed as a
  permission. `GithubClient::capability_probed` adds one `GET /repos` only when the answer
  is `Unknown` for a token, and only for a check a person starts (the task-source save).

### What each kind proves

| Kind | Proof | Verdicts |
|---|---|---|
| App | Stored grants | `Allowed` / `Missing`; never `Unknown` |
| Stored token | Its check: 403 missing, 404/422 unknown, untested unknown | all three |
| Any token, by role | A role below the capability's minimum | `Missing`; a sufficient role is `Unknown` |
| Env token | Nothing recorded | `Unknown` |

GitHub's docs do not say whether `GET /repos` `permissions` reflects a fine-grained token's
own permissions or its user's role, nor that `X-OAuth-Scopes` is sent only for classic
tokens. The conservative reading is taken: a role proves only a lack, a sufficient role is
`Unknown` for every token kind, and `X-OAuth-Scopes` is not read.

### Owner decision

An `Unknown` Issues: write verdict on the task-source save saves the source with a note
(kept in its `config_json` as `write_note` and shown on the form until the next save). A
`Missing` one refuses the save with the cause and the fix.

## Not doing

- No pre-flight gate on merges (`can_merge` stays "a write credential exists").
- No store method, column or migration (the token kind and the probed list ride in the
  stored check's JSON, `#[serde(default)]`).
- `ObserveError`'s Display is unchanged: it is the stored `last_error` text and engine
  health groups by it.
