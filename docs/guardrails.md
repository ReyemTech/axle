# Guardrails: `axl check`

Guardrails are checks a repository keeps next to its code, in `.axle/rules.toml`. An agent
runs `axl check` before it pushes: each rule is a shell command run on the branch's diff, or
a yes/no question a model reviewer answers about it ([Questions](#questions)), and a rule
that fails blocks until it is fixed or the agent gives a reason. The rules file is
versioned and reviewed like the code it guards.

After a run, `axl check` posts the result to the Axle server for the session, or with the
enrolled machine token when no session is available (see [Recording](#recording)); the project's `guardrails.enforce` decides whether
`task_complete` needs a passing result.

Task blocking is a separate state from a guardrail rule blocking `task_complete`. Block only
when the task cannot progress because of an owner decision, another task, or an outside
dependency. Never block to hold a claim; a running subagent or an open PR keeps the claim, so
end the turn. A wait on an open, unstarted task returns a hint to add a `blocked-by` link and
call `task_release`.

## Draft rules from GitHub Actions

Run from anywhere inside the repository.

```sh
axl check init --from-ci
```

Axle reads the repository's `.github/workflows/*.yml` and `*.yaml` files and creates
`.axle/rules.toml.draft`. Review each generated command, its scripts and its path filters.
Copy the reviewed rules into `.axle/rules.toml` or merge them into the existing file.
When you want to create a new live rules file directly, use
`axl check init --from-ci --write`. Both forms create a new file and refuse to replace
their destination. A later `axl check` runs the live rules with your local permissions.

The importer recognizes single-command formatting checks, linters, static analyzers and
direct repository scripts. It assigns local timeouts and drops Cargo's `--locked` flag
when the same command does not already appear in the live local rules. Imported `gofmt -l`
and `gofmt -d` rules block when the formatter lists files or prints a diff. Axle takes positive
`push` and `pull_request` path filters together. If either event has no path filter, the
rule applies to every change. Check wildcard behavior when reviewing the draft because
Axle evaluates the copied filters with globset syntax.

Comments identify skipped workflow steps and give the reason. They cover test suites,
service containers, credentials, deployments, matrix jobs, actions (including setup and
cache), jobs and steps that may continue after errors, complex shell commands, and
unsupported path filters such as `paths-ignore` or negation. Importing only reads workflow
data and validates the draft with Axle's rules parser. It runs no workflow steps and posts
no check result.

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

[[rule]]
id = "docs"
ask = "Does this change alter something a user would notice without updating docs/?"
unless_changed = ["docs/**"]
```

| Key | Required | What it does |
|---|---|---|
| `id` | yes | The rule's name, unique in the file. `--reason` and the output use it. |
| `run` | one of `run` and `ask` | A shell command (`sh -c`), run in the repository root. |
| `ask` | one of `run` and `ask` | A yes/no question about the diff, phrased so that "yes" means the rule is broken ([Questions](#questions)). |
| `paths` | no | Globs (`globset` syntax, relative to the root). The rule runs only when a changed file matches one; without `paths` it always runs. |
| `unless_changed` | no | Globs. The rule does not run when a changed file matches one, e.g. `["docs/**"]` for a rule that asks whether the docs were updated. |
| `timeout` | no | Seconds before the command is killed (default 30). An `ask` rule ignores it (see [Questions](#questions)). |

Unknown keys, an empty or repeated `id`, a rule with both or neither of `run` and `ask`,
and a bad glob make the file invalid (see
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
| `skipped` | It has `paths` and no changed file matches them, a changed file matches its `unless_changed`, or its question got no answer. The note says which. |

For a question, `pass` is "no" in both calls and `BLOCK` is "yes" in either.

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
`skip`), `exit_code`, `timed_out`, `duration_ms`, `reason`, `output` and, when there is
one, `note` (why it was skipped, or what the reviewer said). A question's `output` has the
reviewer's answer in each call.

## Questions

A rule with `ask` instead of `run` is a yes/no question for a model reviewer, for what a
script cannot check ("does this add a store test that runs on SQLite only?"). Phrase it so
that **"yes" means the rule is broken**.

- **Two calls.** Every question that applies goes into one prompt, asked twice: on the diff
  as it is, and on the diff with comment-only lines removed, so a comment cannot talk the
  reviewer out of a "yes". The two calls run at the same time. **A "yes" in either one
  blocks**; "no" in both passes. Anything else is `skipped`.
- **The diff** is `git diff <merge-base>`: committed and uncommitted changes to tracked
  files. Untracked files are not in it; commit them first.
- **Comment-only lines** are added, removed or context lines that are only a comment, by the
  file's extension: `//` and `/* … */` (Rust, C, Go, Java, JavaScript, TypeScript, CSS, …),
  `#` (Python, shell, Ruby, TOML, YAML, `Makefile`, …), `--` (SQL, Lua), and one-line
  `<!-- … -->` (Markdown, HTML, XML). A code line with a trailing comment stays, and a block
  comment is followed within a hunk only. Other files keep every line. It is a line
  heuristic: it only has to keep comments from steering the answer.
- **The reviewer** is `whoami`'s `review_local.reviewer`, read from the server
  (`GET /v1/review-local`) for the session that runs `axl check`. It runs one-shot in the
  repository root with `AXL_SESSION=off`: `codex exec --sandbox read-only
  --skip-git-repo-check -` or `claude -p --tools "" --strict-mcp-config` (no tools, no MCP
  servers: the diff is untrusted text), the prompt on stdin, at most 5 minutes a call.
  It answers one JSON line per question: `{"id": "…", "answer": "yes" or "no", "why": "…"}`.
  `AXL_CHECK_REVIEWER` (`codex`, `claude` or `off`) overrides the server's choice, e.g. in
  CI where there is no session.
- **Skipped, not passed.** A question is `skipped` (neither passed nor blocking, with the
  reason in the note) when `review_local.allowed` is false, no session or server answers,
  the reviewer is not installed, exits non-zero or times out, its answer has no line for the
  question, or the diff is over **200 KiB**.
- **Cost.** `paths` and `unless_changed` keep a question from being asked on a diff it is
  not about. Each answer is cached under `~/.axl/cache/check` (directory `0700`, files
  `0600`), keyed on the reviewer, the question's id and text, and the diff it was asked on,
  so an unchanged diff is never asked twice. Skips are not cached.
- `--reason <id>="why"` overrides a question's block like a command's.

## Recording

After it prints the result, `axl check` sends it to the Axle server
([`POST /v1/checks`](http-api.md#post-v1checks)). It uses the nearest ancestor's Axle session
when available. Without one, it resolves the repository's server and project and reads the
machine token from `~/.axl/config.toml` and its token file. The server records the check on
live tasks in that project whose open PR head branch matches or whose `axl-xxxxxxxx` short id
is in the branch name. It stores the host and token label with the `checked` event and posts
each rule override reason as a thread note. Only checks of the current PR head satisfy the
spec gate; a later head is read separately. One line on stderr says what happened:

Add `--review codex:clean`, `--review codex:findings`, `--review claude:clean` or
`--review claude:findings` to record the local review outcome on the same `checked` event.
Axle carries that review forward when the check is repeated at the same head. A worker receipt,
when present, takes precedence over the local review record.

- `axl check: recorded on axl-1a2b3c4d`;
- `axl check: recorded on axl-1a2b3c4d` for a linked PR or task id;
- `axl check: not recorded: no matching open PR or task id`;
- `axl check: not recorded (<why>)`: no session found, no token, a detached `HEAD`, or the
  server unreachable, refusing or slow (3 seconds). Recording never changes the exit code.

The result also carries the branch's own [acceptance spec](specs.md#completion) results. A
repository with spec files and no rules file still records a result, with an empty rule
list: with no rules nothing blocks, so it passes `guardrails.enforce`. A rules file that
does not load is never recorded as "no rules".

The installed pre-push guard starts `axl check` detached when the pushed branch names a task
spec file and local `HEAD` equals the pushed SHA. Its output appends to `~/.axl/logs/check.log`;
a newer push replaces the prior run. Set `AXL_NO_AUTO_CHECK=1` to skip this automatic run.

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

## In CI

`axl check` runs in any CI job that has `axl` (or the thin `axl-thin`). This repository's
`thin` job runs it on each pull request; the same steps work in another repository's
GitHub Actions workflow:

```yaml
- uses: actions/checkout@v4
  with:
    fetch-depth: 2 # the PR's merge commit and its first parent, the base
# ... install or build axl ...
- name: Guardrails (axl check on the PR diff, advisory)
  if: ${{ github.event_name == 'pull_request' }}
  continue-on-error: true # advisory to start with; drop it once the rules are trusted
  env:
    AXL_CHECK_REVIEWER: 'off' # no model reviewer in CI: `ask` rules are skipped
  run: |
    git update-ref "refs/remotes/origin/$GITHUB_BASE_REF" HEAD^1
    git symbolic-ref refs/remotes/origin/HEAD "refs/remotes/origin/$GITHUB_BASE_REF"
    out="$RUNNER_TEMP/check.json"; rc=0
    # --skip fmt: if your rules have an `fmt` rule that another CI job already runs
    axl check --no-report --json --skip fmt > "$out" || rc=$?
    jq -r '.rules[]? | "\(.id): \(.status) \(.note // "")\n\(.output // "")"' "$out"
    jq -r '.rules[]? | select(.status=="block") | "::warning title=axl check::\(.id) blocks"' "$out"
    jq -e '.rules | length > 0' "$out" >/dev/null || { echo "::error::axl check checked nothing"; exit 1; }
    exit "$rc"
```

- **`fetch-depth: 2`** and the two `git` lines: a pull request's checkout is its merge
  commit, whose first parent is the base branch. Pointing `origin/<base>` and `origin/HEAD`
  at that parent makes the diff exactly the PR's changes, without fetching history.
- **`AXL_CHECK_REVIEWER=off`**: CI has no local reviewer, so questions end `skipped` instead
  of asking the server for one.
- **`--no-report --json`**: CI has no Axle session to post to, and the JSON feeds the
  annotations. Each rule's `status` is `pass`, `block`, `override` or `skip`.
- **The "checked nothing" guard**: `axl check` [fails open](#failing-open) with exit 0 and no
  output. Without the guard a broken rules file or a missing base ref would look like a pass.
- **`--skip <rule-id>`**: leave out rules CI already runs in another job (`fmt`, `clippy`)
  or that need what the runner lacks. Repeat it for each rule.
- Start with `continue-on-error: true`, as above, and make the step blocking once its
  results are trusted and there is a way to override a rule in CI.

## Failing open

`axl check` never blocks because of a problem of its own. In each of these cases it prints
one line on stderr, checks nothing and exits 0:

- the directory is not in a git repository;
- there is no `.axle/rules.toml`, or it has no rules;
- the rules file does not parse or is invalid;
- no default branch is found, or git fails;
- `axl` itself fails.

A rule that times out is not a problem of `axl`'s: it blocks like any other failure.

An interrupted check does not pass either. On Ctrl-C (SIGINT), SIGTERM, SIGHUP (a closed
terminal) or SIGQUIT while a rule or a reviewer runs, `axl check` kills its process group
(both reviewers' groups for a question), waits for it, and exits 128 plus the signal's
number: 130 (SIGINT), 143 (SIGTERM), 129 (SIGHUP) or 131 (SIGQUIT). SIGKILL cannot be
caught: a reviewer then runs on until it ends by itself.
