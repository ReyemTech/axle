# Acceptance specs

An acceptance spec is one behaviour a task's work must show, written as Given/When/Then, with
the command that checks it. The agent proposes specs with its plan; you read them under the
plan and approve them with it. They say, before the work starts, what "done" will mean.

Specs are optional. A plan without them works as before.

## Proposing specs

Pass `specs` to [`task_propose_plan`](mcp-tools.md#task_propose_plan) with the plan:

```json
{
  "id": "01a21e49-40a5-7705-a660-7c73118af37c",
  "plan": "1. Add a token bucket on /login. 2. Return 429 past the limit.",
  "specs": [
    {
      "name": "login-rate-limit",
      "given": "a client that sent 10 logins in the last minute",
      "when": "it sends an 11th",
      "then": "the server answers 429 with a Retry-After header",
      "run": "cargo test --test http login_rate_limit"
    }
  ]
}
```

## The format

| Field | Rule |
|---|---|
| `name` | 1 to 60 characters of `a-z`, `0-9` and `-`; unique in the plan. |
| `given` | The starting state. One line, 1 to 500 characters. |
| `when` | The action. One line, 1 to 500 characters. |
| `then` | The expected outcome. One line, 1 to 500 characters. |
| `run` | The shell command that checks it: exit 0 means it holds. One line, 1 to 500 characters. |

One line means no line breaks, tabs, other control characters or invisible formatting
characters (zero-width, bidi), so what you read is what runs. A plan has at most 20 specs. Leading and trailing spaces are trimmed. A spec that breaks a
rule refuses the whole plan with `invalid specs: <why>`.

## Where they live

- Specs are stored with the plan (in its `plan_submitted` event). A new plan replaces them:
  resubmit the plan with the full list each time.
- The human sees them as an **Acceptance specs** table under the plan, on the task page and on
  the *Needs you* card, marked as agent-written. Approving the plan approves its specs.
- [`task_get`](mcp-tools.md#task_get) lists the latest plan's `specs` and the
  `approved_specs` of the plan the human approved last.

## Running them

The commands and their marks live in the repository, one file per task, named for the task's
short id: `.axle/specs/<short id>.toml`. Write it with the approved specs before the work
starts, each marked `expect = "fail"`, since the behaviour is not built yet:

```toml
# .axle/specs/axl-1db6f3bf.toml
[[spec]]
name = "login-rate-limit"
run = "cargo test --test http login_rate_limit"
expect = "fail"   # remove this line once the behaviour is built
timeout = 120     # seconds; optional, default 600 (10 minutes)
```

| Field | Rule |
|---|---|
| `name` | Required, unique in the file. |
| `run` | Required: a shell command, run as `sh -c` in the repository root. Exit 0 means it passes. |
| `expect` | Optional: `"fail"` marks a spec not built yet. Without it the spec must pass. |
| `timeout` | Optional, in seconds, at least 1; default 600. A spec that runs longer is killed and fails, even one marked `expect = "fail"`. |

[`axl check`](cli.md#axl-check) runs the specs after the guardrail rules. By default it runs
the file whose name is in the branch name (`feat/axl-1db6f3bf-x` runs `axl-1db6f3bf.toml`);
`--all` runs every file. Each spec ends one of four ways:

| Outcome | Mark | Command | Check |
|---|---|---|---|
| `pass` | none | passes | passes |
| `xfail` | `expect = "fail"` | fails | passes |
| `xpass` | `expect = "fail"` | passes | **fails**: the mark is stale, remove it |
| `fail` | none, or any mark when it times out | fails or times out | **fails** |

For a run line that starts with `cargo test`, `axl check` reads the Cargo test harness's
`running N tests` and `test result` counts across the whole command. If every reported binary
ran zero tests, the spec is a hard `fail` with the reason `no tests matched`, even when it is
marked `expect = "fail"`. A run line that starts with `cargo nextest run` gets
`--no-tests=fail` added automatically when it has no `--no-tests` option already. Nextest's
fail policy exits with its no-tests code, which `axl check` reports the same way. A spec's
explicit nextest policy stays in effect. Commands with no recognized test-count output and
other kinds of commands keep their existing exit-code behavior.

`xpass` failing the check is strict xfail: a spec can only stop being marked in a diff that
removes the mark, and a mark cannot go stale unnoticed. `axl check` never reads the test's
output beyond these explicit Cargo test counts and nextest's empty-selection message, so specs
for other languages continue to work from their exit code.

## Correcting an approved spec

Sometimes an approved spec turns out wrong once the work starts: the test has another name,
or the command needs a feature flag. The holder of the claimed task proposes the correction
with [`task_propose_plan`](mcp-tools.md#task_propose_plan) on the same task: `plan` says why,
and `specs` is the full new list.

```json
{
  "id": "01a21e49-40a5-7705-a660-7c73118af37c",
  "plan": "The rate-limit test lives in the server binary, not http.",
  "specs": [
    {
      "name": "login-rate-limit",
      "given": "a client that sent 10 logins in the last minute",
      "when": "it sends an 11th",
      "then": "the server answers 429 with a Retry-After header",
      "run": "cargo test --test server login_rate_limit"
    }
  ]
}
```

The task stays `claimed` and keeps its lease; the agent keeps working. The approved specs
still hold, for `task_complete` and auto-complete too, until the owner decides. A newer
proposal replaces one still waiting, and a new plan or a new holder (a release or another claim) drops it. The list must differ from the
approved one and hold at least one spec.

The owner sees an **Approve spec change** card in Needs you and the same panel on the task
page: the reason, then each spec the change touches, in words (a changed check command from
the old to the new one, a changed wording, a spec added, a spec removed), with the approved and proposed Given/When/Then of each changed field and the whole Given/When/Then of an added spec. **Approve spec
change** makes the new list the approved specs; **Reject spec change** keeps the old ones.
Either can carry a note. The agent gets the decision as a message and is woken. `task_get`
shows a waiting change as `pending_spec_change`.

## Completion

`axl check` posts the results of the branch's own spec file to the server with the commit it
ran on (`POST /v1/checks`). A local Axle session records on its held task as before. Without
a session, the enrolled machine token records on the task linked to an open PR for the
repository and branch, or on the task whose `axl-xxxxxxxx` short id is in that branch name.
The event records the machine host and token label. For a head, each approved spec has one
status, from the newest result recorded for that head:

| Status | Means |
|---|---|
| `pass` | Reported passing, no mark. |
| `xfail` | Reported failing, marked `expect = "fail"`. |
| `xpass` | Reported passing while marked: remove the mark. |
| `fail` | Reported failing with no mark, or timed out. |
| `drift` | The reported `run` is not the approved one (spaces at either end aside). |
| `unreported` | No result for this head, the spec is not in it, or the run had uncommitted changes. |

[`task_complete`](mcp-tools.md#task_complete) refuses until every approved spec is `pass` or
`xfail` at the task's pushed head, with `spec <name> is <status> at <sha>: …`. So does
[auto-complete](delivery.md#auto-complete)'s clean-PR branch, at the top PR's head. A merge
is the owner's decision and completes the task whatever its specs show. A task without
approved specs is not affected, and neither is one whose plan was approved before specs.
The task page and board name the first spec still holding auto-complete at the current PR
head and tell the owner to run `axl check` on the branch.

A coordinator can explicitly complete a parent that has no push of its own. Close every
direct child first. At least one must be done. For each approved parent spec, a done
child must have a clean, passing check at its current pushed head, with no unpushed work.
The report must name the parent's spec file and return `pass` or `xfail` for the approved
name and command.
Different children can cover different specs. Cancelled children contribute no results.

For a child that supplies evidence, put its short ID first and the parent's short ID in the
same branch name, for example `feat/axl-1234abcd-axl-5678ef90-login`. Pin the child's
workspace to that branch, commit the spec file, run `axl check --all` from a clean worktree
and push the checked commit before closing the child. The completion event records which
child and commit covered each spec. A parent with a recorded push uses its own head. A child
without approved specs of its own shows the parent's on its PR checklist, as its check at
the head reported them: "Specs (axl-<parent>): N of M".

The result is the agent's own report. The CI job below runs the same commands where nobody
can skip them; until a repository has it, treat a status as the agent's claim.

In CI, run `axl check --all --no-report` as a plain job: it needs no Axle server, and a stale
mark or a failing spec turns it red. A spec file that does not parse prints one line on
stderr and only its own specs do not run; the other files' specs still run.
