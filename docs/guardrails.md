# Guardrails: `axl check`

Guardrails are checks a repository keeps next to its code, in `.axle/rules.toml`. An agent
runs `axl check` before it pushes: each rule is a shell command run on the branch's diff, and
a rule that fails blocks until it is fixed or the agent gives a reason. The rules file is
versioned and reviewed like the code it guards.

After a run, `axl check` posts the result to the Axle server for the session that runs it
(see [Recording](#recording)); the project's `guardrails.enforce` decides whether
`task_complete` needs a passing result.

## The rules file

```toml
# .axle/rules.toml

[[rule]]
id = "migrations"
run = "scripts/guardrails/migrations.sh"
paths = ["migrations/**"]

[[rule]]
id = "metered"
run = "scripts/guardrails/metered.sh"
paths = ["src/store/**"]
timeout = 60
```

| Key | Required | What it does |
|---|---|---|
| `id` | yes | The rule's name, unique in the file. `--reason` and the output use it. |
| `run` | yes | A shell command (`sh -c`), run in the repository root. |
| `paths` | no | Globs (`globset` syntax, relative to the root). The rule runs only when a changed file matches one; without `paths` it always runs. |
| `timeout` | no | Seconds before the command is killed (default 30). |

Unknown keys, an empty or repeated `id` and a bad glob make the file invalid (see
[Failing open](#failing-open)).

## What a rule sees

- **The diff.** The changed files are those that differ from the merge-base of `HEAD` with
  the default branch: committed, staged or only in the working tree, plus untracked files
  git does not ignore. A deleted file is listed too, and a rename lists both names. The
  default branch is `origin/HEAD`'s target, else the first of `origin/main`,
  `origin/master`, `main`, `master` that exists.
- **`AXL_CHANGED_FILES`**: those paths, relative to the root, one per line. It is unset
  when the list is over 64 KiB (an environment variable that large can stop a command from
  starting); **`AXL_CHANGED_FILES_FILE`**, always set, names a file with the same list.
- **No stdin.** stdout and stderr are kept together; the end of a failing rule's output is
  shown under the table.
- The command runs in its own process group. The whole group is killed at the timeout, and
  when the command exits, so nothing it started in the background runs on.
  Rule commands are code from the branch and run with the agent's rights, like its tests.

## Results

| Result | When |
|---|---|
| `pass` | The command exited 0. |
| `BLOCK` | It exited non-zero, was killed, or timed out, and has no reason. |
| `overridden` | It failed, and `--reason <id>="why"` gave a reason. |
| `skipped` | It has `paths` and no changed file matches them. |

`axl check` exits **1** when any rule blocks and **0** otherwise. A reason for a rule that
passed is not shown; a reason for an id the file does not have is ignored with a line on
stderr.

```sh
axl check
axl check --reason docs="internal refactor, nothing a user sees"
axl check --json
```

## Output

The terminal output is a table (rule, result, time, note), the end of each failing rule's
output, and a summary line. Under it is a block for the pull request body:

```markdown
### Guardrails

`axl check` on `4f1c2a9be0d3` against `origin/main` (`cd583bd3a1e0`):

| Rule | Result | Note |
|---|---|---|
| `migrations` | skipped | no changed file matches its paths |
| `docs` | overridden | exit 1; reason: internal refactor, nothing a user sees |
```

Paste it into the pull request body, so a reviewer sees which rules ran and why any was
overridden.

`--json` prints only the result as JSON: `head`, `base` (the merge-base), `base_ref`,
`changed_files`, and `rules`, each with `id`, `status` (`pass`, `block`, `override`,
`skip`), `exit_code`, `timed_out`, `duration_ms`, `reason` and `output`.

## Recording

After it prints the result, `axl check` sends it to the Axle server
([`POST /v1/checks`](http-api.md#post-v1checks)) for the agent session that runs it, found
like the git guard finds it (the session file of the nearest ancestor process). The server
records it as a `checked` event on each task that session holds on the checked-out branch,
and posts each reason as a thread note. One line on stderr says what happened:

- `axl check: recorded on axl-1a2b3c4d`;
- `axl check: not recorded: this session holds no task on this branch`;
- `axl check: not recorded (<why>)`: no session found, no token, a detached `HEAD`, or the
  server unreachable, refusing or slow (3 seconds). Recording never changes the exit code.

The project setting `guardrails.enforce` ([configuration](configuration.md)) then decides
what `task_complete` does when the task's pushed head has no passing or overridden result:

| `guardrails.enforce` | `task_complete` without a passing result for the pushed head |
|---|---|
| `off` (default) | completes. |
| `warn` | completes and adds a thread note. |
| `block` | refuses, naming the head; run `axl check` (with `--reason` for a rule you override) and retry. |

A result counts only for a clean tree: a run with uncommitted changes (or untracked files)
is recorded but never passes, since no push carries that tree. Commit, then check. The
tree is read before the rules run, so a rule that writes files does not count. Keep
scratch files out of the worktree or in `.gitignore`.

`whoami` returns `guardrails` (`enforce`, and `command`: `axl check`), and the Axle rules
ask agents to run it before each push. After a `git push` from a worktree with a
`.axle/rules.toml`, the `post-tool-use` hook reminds the agent once when the pushed head has
no passing or overridden result on the tasks it went on. The reminder never blocks, and a
hook that cannot ask the server says nothing.

A task with no recorded push is never held. The delivery engine's auto-complete is not
gated: it already needs a clean review. `block` is a nudge, not a security boundary: the
result is reported by the agent's own machine.

## Seeing results

The task page's **Checks** panel shows the newest check of the task's pushed head with each
rule's outcome and reason, and flags a pushed head with no check or a last check of an older
head. **Metrics** lists each rule's blocks and overrides in the period, most blocks first,
and marks a rule overridden as often as it blocks: that rule is likely too strict. A rule
that never appears never fired. `GET /v1/metrics` returns the same counts as
`guardrail_rules`. See [the web UI](web-ui.md#task-page) and
[process metrics](process-metrics.md#guardrail-rules).

## Failing open

`axl check` never blocks because of a problem of its own. In each of these cases it prints
one line on stderr, checks nothing and exits 0:

- the directory is not in a git repository;
- there is no `.axle/rules.toml`, or it has no rules;
- the rules file does not parse or is invalid;
- no default branch is found, or git fails;
- `axl` itself fails.

A rule that times out is not a problem of `axl`'s: it blocks like any other failure.

An interrupted check does not pass either. On Ctrl-C (SIGINT) or SIGTERM while a rule runs,
`axl check` kills the rule's process group, waits for it, and exits 130 (SIGINT) or 143
(SIGTERM).
