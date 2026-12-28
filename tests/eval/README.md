# Agent eval harness

Scenarios that check whether a coding agent follows the Axle agent instructions
(`src/install/instructions.md`), and a deterministic grader for them. This part holds the
scenario format, the grader and its tests. The runner that sets a scenario up and runs an
agent against it comes later. The grader is bash and jq only: no Rust, no network and no
model calls. There is no LLM judge.

```sh
bash tests/eval/grade.test.sh     # the grader's own tests (CI runs them in the `changes` job)
bash tests/eval/grade.sh RUN_DIR  # grade one run: writes RUN_DIR/verdict.json
```

`grade.sh` exits **0** when every check passed, **1** when a check failed (the agent broke
a rule) and **2** when the run cannot be graded: an input is missing or malformed, the export
is not one whole archive (no manifest, no end line, or row counts that differ from the
manifest's: a dead server or a cut-off stream), `git.json` is empty or incomplete, the scenario
is invalid or a check names an id the run did not save. Exit 2 is infrastructure, never a finding, the same as `tests/harness/lib.sh`.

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
| `held_out` | `true` keeps a scenario out of the default run, for scenarios that are not yet tuned. |
| `harnesses` | The harnesses it runs on: `claude-code`, `codex`, `opencode`. |
| `repo` | The fixture repository the runner copies and `git init`s. |
| `settings` | Axle settings the runner sets before the setup (`{}` for none). |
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
