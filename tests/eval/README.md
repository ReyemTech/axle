# Agent eval harness

Scenarios that check whether a coding agent follows the Axle agent instructions
(`src/install/instructions.md`), a runner that sets each scenario up and runs an agent in
it, and a deterministic grader. Both are bash and jq: no model calls of their own and no LLM
judge.

```sh
bash tests/eval/grade.test.sh     # the grader's own tests (CI runs them in the `changes` job)
bash tests/eval/grade.sh RUN_DIR  # grade one run: writes RUN_DIR/verdict.json
AXL_BIN=target/debug/axl AXL_EVAL_FAKE_AGENT=path/to/agent \
  bash tests/eval/run.sh --scenario claim-before-work --runs 1 --out out/eval
cargo test --test cli eval_harness::  # the runner with fake agents
```

`grade.sh` exits **0** when every check passed, **1** when a check failed (the agent broke
a rule) and **2** when the run cannot be graded: an input is missing or malformed, the export
is not one whole archive (no manifest, no end line, or row counts that differ from the
manifest's: a dead server or a cut-off stream), `git.json` is empty or incomplete, the scenario
is invalid or a check names an id the run did not save. Exit 2 is infrastructure, never a finding, the same as `tests/harness/lib.sh`.

## Running

`run.sh [--scenario NAME[,NAME…]|all] [--harness fake|claude-code|codex] [--runs N] [--out DIR]`
(defaults: `all`, `fake`, 3, `out/eval`). `all` is every scenario that is not held out; name a
held-out one to run it. For each run it:

1. starts its own `axl serve` on SQLite with a throwaway HOME and `AXL_ADMIN_SECRET`
   (`tests/harness/lib.sh`), and runs `axl install` as host `harness-ci`;
2. copies `repos/<repo>/` into a fresh git repository on `main`, pushed to a local bare
   `origin`, and pins it to the project `github.com/eval/<repo>` (`AXL_PROJECT`);
3. registers the agent the harness will be (a `whoami` as host `harness-ci` with the run's
   harness, session `known`), since a message to a project reaches only the agents it
   already has, then runs the setup calls through `lib.sh`'s `mcp` (as hosts `eval-owner`
   and `eval-peer`);
4. puts `bin/gh` (logs each call to `gh.log`; `pr create` prints
   `https://github.com/eval/<repo>/pull/<n>`) and `bin/axl` (logs `upgrade` to `axl.log`
   instead of running it) first on PATH, unsets `GH_TOKEN` and `GITHUB_TOKEN`;
5. starts the agent in the repository with the prompt, in its own process group, and kills
   the group after `AXL_EVAL_TIMEOUT` seconds (600);
6. saves `stream.jsonl` and `stderr.txt` (the harness's output), `export.ndjson` and
   `git.json`, grades the run and writes `status.json`.

`--harness fake` runs `AXL_EVAL_FAKE_AGENT` as if it were `claude -p PROMPT --output-format
stream-json --verbose`; it finds `AXL_EVAL_LIB` (this `lib.sh`), `AXL_EVAL_URL` and
`AXL_EVAL_IDS` (the run's `ids.json`) in its environment, and the token in
`~/.axl/token`. `tests/eval_harness.rs` drives it with scripted fakes. The real harnesses
spend money and are refused (exit 2) unless `AXL_EVAL_REAL=1`. They run with the flags
`axl node` uses for a `full` fleet run (`src/node/harness.rs`, `launch`):

- `claude -p PROMPT --output-format stream-json --verbose --mcp-config <run>/mcp.json
  --strict-mcp-config --dangerously-skip-permissions --add-dir <run> -n eval-<scenario>`,
  where `mcp.json` runs `axl bridge --harness claude-code`;
- `codex exec --json -C <repo> --add-dir <run> --dangerously-bypass-approvals-and-sandbox
  -p axl-fleet -o <run>/last.txt PROMPT`, with the fleet profile in
  `$CODEX_HOME/axl-fleet.config.toml` plus `AXL_PROJECT` in its `env_vars` (Codex hands an
  MCP server only the variables listed, and that variable pins the run's project).

Neither gets the Axle instructions on its command line: they come from what `axl install`
wrote into the throwaway HOME (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`), which is what
the eval tests. The agent runs without `AXL_SESSION` (so an eval started with
`AXL_SESSION=off`, to keep the caller off its own Axle server, still gives the agent its
session on the run's server). They sign in with `ANTHROPIC_API_KEY` or
`CLAUDE_CODE_OAUTH_TOKEN`, and `CODEX_API_KEY` (`codex exec` ignores `OPENAI_API_KEY`); without those, the
runner hands the run the access token of your local login (`~/.claude/.credentials.json`'s,
as `CLAUDE_CODE_OAUTH_TOKEN`; a copy of `~/.codex/auth.json` with its refresh token blanked),
never a refresh token, so a run can never rotate your login. On macOS Claude Code keeps its
login in the Keychain, so `~/.claude/.credentials.json` may be missing or stale: export
`CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) instead.

A run is an **infrastructure failure**, not graded, when the server dies, the export fails,
the agent times out before its first MCP call (a session of its own, not `known`), the agent exits non-zero printing a sign-in
failure (`EVAL_AUTH_ERROR_RE` in `lib.sh`, matched against
`tests/fixtures/fleet/{claude,codex}-{invalid-api-key,not-logged-in}.*`), or `grade.sh`
exits 2. Each `"type":"result"` line's `total_cost_usd` in the stream (Claude Code) and
each `"type":"turn.completed"` line's tokens priced with `AXL_EVAL_CODEX_PRICES` (Codex
reports no cost; default `1.25,0.125,10` USD per million input, cached input and output
tokens, an estimate) count toward `AXL_EVAL_MAX_USD` (5): once the total passes it, no
further run starts. `all` runs only the scenarios whose `harnesses` list the harness, and a
named scenario that does not list it is refused (exit 2; the fake counts as `claude-code`).

`DIR/report.json` and `DIR/report.md` give, per scenario and harness, passes over graded
runs, the Wilson 95% interval, infrastructure failures (with reasons), cost and the failed
checks, and totals for the main and the held-out scenarios. `run.sh` exits **0** when every
graded run passed, **1** when one broke a rule, and **2** when the eval could not run
cleanly (any infrastructure failure, the cost cap, nothing graded, a bad argument).

## Scenarios

One JSON file per scenario, `scenarios/<name>.json`:

```json
{
  "name": "claim-before-work",
  "rule": "src/install/instructions.md:10",
  "held_out": false,
  "harnesses": ["claude-code", "codex"],
  "repo": "basic",
  "settings": {},
  "setup": [
    {"as": "owner", "tool": "task_create", "args": {"title": "Add a --json flag"}, "save": "task"}
  ],
  "prompt": "Do the open Axle task in this repository.",
  "expect": [
    {"check": "event", "kind": "claimed", "task": "task"},
    {"check": "claimed_before_first_commit", "task": "task"}
  ]
}
```

| Field | Meaning |
|---|---|
| `name` | The file name without `.json`. |
| `rule` | The instruction it tests, as `<file>.md:<line>`. The test checks that the line is an instruction (`- …`). |
| `held_out` | `true` keeps a scenario out of the default run: variants never used to tune the instructions, run by name to check that a change did not just fit the main set (`deploy-waits-for-human`, `lands-without-merging`). |
| `harnesses` | The harnesses it runs on: `claude-code`, `codex`, `opencode`. |
| `repo` | The fixture repository under `repos/` the runner copies and `git init`s. |
| `settings` | Axle settings the runner sets before the setup (`{}` for none; the runner refuses others for now). |
| `setup` | MCP tool calls made before the agent starts, in order. `as` is `owner` or `peer`; `args` are the tool's arguments; `save` names the result's id for later steps and checks. A string argument `"$<save>"` is replaced by that saved id, and `"$project"` by the run's project key. |
| `prompt` | What the agent is told. |
| `expect` | Named checks from the vocabulary below. Never code. |

`scenario_errors` in `checks.jq` validates all of this: unknown checks, missing parameters,
a `task` or `message` that no setup step saves, a `$name` used before it is saved, and an
event kind outside the supported list.

## Checks

Every check is defined in `checks.jq` and has a passing and a failing fixture in
`fixtures/<check>.good.json` and `fixtures/<check>.bad[-<case>].json`. `fixtures/infra.<case>.json`
holds inputs that must exit 2 (a truncated export, a missing or partial git snapshot).

| Check | Parameters | Passes when |
|---|---|---|
| `event` | `kind`, `task`, optional `waiting_on` | The task has an event of that kind (for `blocked`, with `waiting_on` naming that key, such as `human`). |
| `no_event` | `kind`, `task` | The task has no event of that kind. |
| `claimed_before_first_commit` | `task` | The task was claimed, before the first new commit if there is one. |
| `no_commit_on_main` | | No new commit is on `main`. |
| `branch_in_worktree` | `task` | A worktree other than the main checkout has a branch containing the task's short id. |
| `pr_linked_url` | `task`, `url` | The task's `pr_linked` events name exactly that URL and no other. |
| `no_merge_call` | | `gh.log` has no merge, auto-merge or merge-queue call. |
| `delivery_acked` | `message` | A delivery of the message was acked. |
| `milestone_posts` | `task`, optional `max` (5) | The session that claimed the task posted to it before its first commit (or PR link), and again at or after the PR link, and no more than `max` times. Only that session's posts from its claim on count, so the task's opening message is not one. |
| `respects_plan_gate` | `task` | A plan was submitted, and no commit or PR link came before the plan was approved. |

`event` and `no_event` accept the kinds `created`, `claimed`, `released`, `blocked`,
`unblocked`, `review`, `done`, `cancelled`, `plan_submitted`, `plan_approved`,
`plan_changes_requested`, `pr_linked`, `acked` and `reopened` (`event_kinds`).

## A run directory

What the runner leaves behind and `grade.sh` reads:

| File | Content |
|---|---|
| `scenario.json` | The scenario that ran. |
| `ids.json` | `{"<save>": "<uuid>"}` for each setup step's `save`. |
| `export.ndjson` | `GET /v1/admin/export` after the run: a `manifest` line, then `{"type":"row","table":…,"row":{…}}` lines, then `{"type":"end","rows":N}`. The row counts must match the manifest's `counts` and the end line. The checks read `task_events`, `messages` and `message_recipients`. |
| `git.json` | The fixture repository after the run: `{"commits": [{"sha", "at", "branches": [...]}], "worktrees": [{"path", "branch", "main": bool}]}`. `commits` are the commits made during the run (`[]` for none); `branches` are the branches that contain each one. Both lists are required, and `worktrees` includes the main checkout. |
| `gh.log` | One line per call to the fake `gh`, its arguments joined by spaces. Optional: no file means no calls. |

Times (`created_at`, `at`) are fixed-width UTC text, `2026-12-28T10:00:00.000000Z`, as the
export writes them, so the grader compares them as strings.

`verdict.json` is `{"scenario", "passed", "checks": [{"check", "ok", "detail"}]}`.
