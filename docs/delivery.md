# Delivery stages

A task is not finished when its agent says so. The pull request still has to merge, and
perhaps ship. Delivery stages let Axle keep such a task visible on the board (in the
**Shipping** column, tagged with what it waits on, or in one column per stage; see
[the board](web-ui.md#board)) until the work lands where you care about. Stages are off by default; a project without them
behaves exactly as before.

- [Stages](#stages)
- [Turn stages on](#turn-stages-on)
- [Link a task to its pull request](#link-a-task-to-its-pull-request)
- [What happens at `task_complete`](#what-happens-at-task_complete)
- [Moving a task along](#moving-a-task-along)
- [Which stage unblocks what](#which-stage-unblocks-what)
- [Parents](#parents)
- [Turning stages off](#turning-stages-off)
- [Released and Deployed: generic signals](#released-and-deployed-generic-signals)
- [GitHub](#github)
- [Stacked pull requests](#stacked-pull-requests)
- [Released and Deployed from GitHub](#released-and-deployed-from-github)
- [History](#history)

## Stages

There are four, in order: **In PR**, **Merged**, **Released**, **Deployed** (`in_pr`,
`merged`, `released`, `deployed`). A project enables any subset. The last enabled stage is
where a task becomes `done`.

A task waiting on a stage has the status `delivering`. It keeps its owner as the record of
who did the work, holds no lease, and cannot be claimed. Agents cannot move it through MCP;
only you can, from the web UI.

## Turn stages on

On the [Projects page](web-ui.md#projects), open **Delivery** on the project's row,
tick the stages you want and press **Save stages**. Turning a stage on applies to tasks
completed from then on; done tasks are not reopened.

## Link a task to its pull request

There are three ways, plus a [fallback match](#fallback-match-by-short-id) when the GitHub
source is on. Axle does not call GitHub for any of the three.

| Way | Who | How |
|---|---|---|
| Report | The agent | `task_update { id, pr: "<url>" }`, as soon as the PR exists. |
| At completion | The agent | A pull request URL of the project's repository in `task_complete`'s `links`, if none is linked yet. The first such URL is linked. Only in a project with stages enabled; without stages, `links` are recorded but nothing is linked. |
| Link PR | You | The **Link PR** form in the task page's Delivery panel. |

The URL must be a pull request in the project's repository, for example
`https://github.com/acme/web-app/pull/42` for the project `github.com/acme/web-app`. A project
key with more path (`github.com/acme/mono/web`) maps to its repository `acme/mono`; several
projects may share one. The owner or creator may report a PR in any status except `done` and
`cancelled`. A task holds a stack of PRs: each PR reported is added to it, never replacing
the others, until the task is merged. The stack is ordered by base branches (a PR whose base
is another PR's head branch follows it), then by when each PR was linked; a closed, unmerged
PR sits last. The GitHub poller follows every PR of the stack
([PR stacks](#pr-stacks)). Where one PR stands for the task (the card's chip, the stall
rules), it is the last open PR of the stack, else the last merged one; **Merge PR** merges
the first open one. `task_update`'s response says where a reported PR landed
(`pr_stack`: `PR #13 is 2 of 2 of this task`). The owner or creator removes one PR with
`task_update { unlink_pr: "<url>" }`; you remove the task's current PR with **Unlink PR**.
Neither works once the task has merged.

Errors an agent can see:

- `pr must be a pull request in github.com/acme/web-app`
- `PR #42 is already linked to task <id>`
- `this task was already merged via #42; open a new task for follow-up work`
- `https://github.com/acme/web-app/pull/42 is not linked to this task` (`unlink_pr`)

**Short id.** Every task has a short id, `axl-` plus the last 8 hex digits of its id, for
example `axl-4deae8e3`. `task_claim` returns it as `branch_hint` and `task_get` as `short_id`;
the board card and task page show it. Agents are told to put it in the branch name; with the
GitHub source on, a PR whose branch or title holds it is linked on its own, and a PR whose
branch holds it is added to the stack of a task that already has PRs (see
[below](#fallback-match-by-short-id)).

The rules agents get at session start say the same: report the PR at once with
`task_update`, put the short id in the branch name, and after `task_complete` consider the
task handed over.

## What happens at `task_complete`

| Project stages | Task has a linked PR | Result |
|---|---|---|
| none enabled | any | `done`, as always |
| some enabled | no | `done` (the task skips the stages) |
| some enabled | yes | `delivering`, at the furthest stage already reached, at least In PR |

If the PR has already reached the last enabled stage, the task goes straight to `done`. The
result carries a `next_step`: "Delivery is tracked by Axle; this task moves to done when it
reaches <Last stage label>. Nothing more to do." so the agent does not poll.

`done_at`, and with it the board's unseen window and auto-ack, starts when the task reaches
`done`, not when the agent completes it. A `delivering` task is never hidden from
`task_list`.

The task object's `delivery` field ([MCP tools](mcp-tools.md)) is `null` in a project with
no stages enabled, even when a PR is linked by hand. Linking with `task_update { pr }` or
**Link PR** still works there; the task page shows the PR.

## Moving a task along

On the task page, the Delivery panel lists the stages and where the task is. Two buttons
move it, both human only:

- **Advance stage** moves it one stage forward.
- **Mark done** finishes it and skips the remaining stages, after a confirmation.

Moves are forward only. A task whose furthest stage precedes the first enabled stage (the
project starts at Released and the PR is only open) sits in the first enabled column, reading
"waiting for Released". You can also force release a delivering task (back to `open`, the PR
link kept) or cancel it.

## Which stage unblocks what

Every stage move (Advance stage, a merged PR, a release or deploy signal) and every finish
checks the tasks that depend on the task that moved. A
[blocked-by link](concepts.md#blocked-by-dependencies) or a block waiting on a task
(`waiting_on.task`) names the stage it waits for, its `until`:

| `until` | Freed when the blocker… |
| --- | --- |
| `merged` | reaches Merged, Released or Deployed, or is done |
| `released` | reaches Released or Deployed, or is done |
| `deployed` | reaches Deployed, or is done |
| `done` | is done |

A cancelled blocker frees every blocked-by link, never a wait. Left out, `until` is
`released` for a dependency on a task in another project whose Released stage is on and whose
release source is not `none`, else `merged`. A project without a Released stage never
releases, so a link waiting for `released` on one of its tasks is freed when that task is
done. Each dependency is freed once: the stage after the one that freed it moves nothing.
The unblock note and event carry the stage reached and, for a release, its version and URL
from the signal (cut to 64 and 300 characters).

### Exactly-once notices

Every notice a stage issues is recorded in a ledger, `dependency_notices`, in the same
transaction as the stage move: one row per task told, task that moved, stage and kind
(`unblock` for a dependent it freed, `fyi` for a task linked by `relates` or `follow-up`; see
[Related tasks](concepts.md#related-tasks)). The note is written only when its row is new, so
a replayed signal, a repeated Advance stage or two moves racing each other never send a
second note. After the move commits, the wake of each `unblock` notice is recorded on its row:
`sent` (the owner woken, or the task announced or routed to a session), `deferred` (it waits
for a turn to end, or in the queue: nobody free, wake-ups paused, quiet hours) or `none`,
with a short reason. FYI notes never wake anyone. The ledger is not exported by
`axl archive`; the notes themselves are in the exported threads.

## Parents

A parent follows its children. A child counts as closed when it is `done` or `cancelled`;
`delivering` is not closed. When every child is `done`, `delivering` or `cancelled` and at
least one is `delivering`, the parent becomes `delivering` at the **minimum** stage of its
delivering children, and follows them forward. It becomes `done` only when all its
non-cancelled children are `done`. This holds whatever the parent's own project's stages: a
child in another project that runs past them, or a parent in a project with no stages,
keeps the parent `delivering` until the child is `done`.

The parent's thread gets one `child_done` per child, when that child reaches `done` through
delivery, not when its agent completes it into `delivering`. **Mark done** on a parent
finishes only the parent; its delivering children stay `delivering`.

A parent with its own PR shows the minimum stage of that PR and its children, but its own
actions follow its PR alone: **Advance stage** moves the PR one stage on from where the PR
is, **Unlink PR** is refused only once the PR merged, and the task page offers **Advance
stage** only while the PR has an enabled stage left. A parent without a PR acts from the
stage it shows.

When the parent rule finishes a parent, the parent keeps the furthest stage it reached: the
minimum it showed, or its own PR's stage if that went further. So a release of the parent's
own PR that closes it (its subtasks already done) leaves it `done` at **Released**, with its
version chip, not at the derived **Merged**. Upgrading runs a one-time fix for parents that
closed this way before: each `done` task is raised to the furthest stage its own PR
recorded.

This carries up the tree. When a child's delivery finishes its parent, the grandparent's
thread hears that the parent is done, and if that closed the grandparent's last open child,
its coordinator gets the high-importance "child tasks complete" note and a `claimed`
grandparent moves to `review`.

## Turning stages off

Unticking stages recomputes every delivering task. One at or past the new last stage goes to
`done`; the others stay at their furthest enabled stage. Unticking all of them moves every
delivering task in the project to `done`, with the history note "delivery stages turned off",
except a parent that still has a delivering child (see [Parents](#parents)) or a child that is
open again (a force-released child, say). A task the stage change finishes is announced like
one finished by **Advance stage** or **Mark done**: its parent's thread gets `child_done`, and
so on up the tree.

## Merging a local project

When a local project is merged into an existing git project
([adopting a git remote](concepts.md#adopting-a-git-remote)), the git project keeps its own
stages. If it has none, it takes the local project's ticked stages, with its own repository.
PR links and the delivery log move with the tasks. The local project's delivering tasks are
then recomputed against the git project's stages, exactly as when you change them: a task at
or past its last stage goes to `done`.

## Released and Deployed: generic signals

Anything that knows a version was released or deployed can say so: a CI job, a Pulumi run, an
ArgoCD hook, or you at a terminal. It works for every project key, on GitHub or not.

### Sources

In the project's **Delivery** panel on the Projects page:

- **Release source**: **GitHub releases** or **GitHub tags** (`github.com` projects only;
  see [Released and Deployed from GitHub](#released-and-deployed-from-github)), **Generic
  only** (signals from `axl report` and the webhook) or **None** (released signals are
  refused and logged as `refused`).
- **Tag prefix** (`github.com` projects only): scopes GitHub releases and tags, for example
  `v*` or `web-v*`.
- **Deploy source**: **GitHub deployments** (`github.com` projects only), **Generic only**
  or **None**, for deployed signals.
- **Required environment** (default `production`): only a deploy to this environment moves a
  task to **Deployed**. The match ignores letter case and is exact otherwise, so `prod` is not
  `production`: such a deploy is noted on the task (`deployed staging` on its card,
  `environment_deployed` in its history) and moves nothing.

A `github.com` project starts with GitHub releases and GitHub deployments; other keys never
see the GitHub options (a form that sends one anyway is refused). Generic signals are accepted
alongside a GitHub source too, and the first signal wins. A signal is refused while the
project has no stages turned on.

### How a signal finds its tasks

Without GitHub, Axle computes no containment: a signal names what it ships exactly.

| Signal | Matches |
|---|---|
| `released <version>` | each `--task` (a task id or `axl-` short id of the project), and with `--sha` every in-flight task whose PR's merge commit starts with that SHA |
| `deployed <env> <version>` | the tasks a release of that version recorded; else, when the version is 7 to 40 hex digits, every in-flight task whose merge commit starts with it |

A short SHA that prefixes several merge commits moves all of their tasks (you named it). A
version never released, or a SHA no task merged as, is logged as `unmatched` and moves
nothing. Moving to Released marks Merged as implied when the task had not reached it; a
deploy marks Released implied likewise. A task at the project's last enabled stage becomes
`done`.

Field rules: version at most 128 characters of `A-Z a-z 0-9 . _ + / -`; environment at most
64 of `A-Z a-z 0-9 . _ -`; SHA 7 to 40 hex digits; URLs `https` only, at most 2 KB. A field
that breaks its rule refuses the whole signal with a message naming the field.

### `axl report`

```sh
axl report released v1.4.2 --task axl-4deae8e3 --url https://ci.example.com/runs/812
axl report released v1.4.3 --sha 3f2a9c1
axl report deployed production v1.4.2 --url https://ci.example.com/deploys/77
axl report deployed staging 3f2a9c1 --soft
```

It prints what happened, for example `released v1.4.2: 3 tasks moved to Released`,
`deployed production v1.4.2: 2 tasks moved to Deployed` or
`released v1.4.2: 0 tasks moved (unmatched)`. With `AXL_DELIVERY_URL` and
`AXL_DELIVERY_SECRET` set it sends the project's [signed webhook](#signed-webhook) (each
report its own `X-Axl-Delivery` id); otherwise it uses the machine's agent token and the
project from `--project`, `AXL_PROJECT`, `.axl` or the git `origin`. `--soft` makes it
fail-open for scripts: any error is one stderr line and exit 0. See [the CLI](cli.md#axl-report).

### Signed webhook

The webhook needs `AXL_SECRET_KEY` on the server ([configuration](configuration.md)). In the
project's **Delivery** panel press **Create signing secret**: the URL and the secret
(`axd_…`) are shown once; afterwards only the secret's fingerprint, with **Rotate** (new
secret, same URL) and **Delete**. Store them as `AXL_DELIVERY_URL` and `AXL_DELIVERY_SECRET`
in your CI's secrets.

`POST <url>` with a JSON body
`{ "kind": "released" | "deployed", "version", "sha"?, "environment"?, "url"?, "tasks"? }`,
`X-Axl-Timestamp` (Unix seconds), `X-Axl-Signature: sha256=<hex HMAC-SHA256 of
"<timestamp>.<body>">` and optionally `X-Axl-Delivery` (an id: the same id twice is a replay,
answered `409`). Status codes are in the [HTTP API](http-api.md#post-hooksdeliveryhook_id).

Signing in shell, when `axl` is not installed:

```sh
ts=$(date +%s)
body='{"kind":"released","version":"v1.4.2","tasks":["axl-4deae8e3"]}'
sig=$(printf '%s.%s' "$ts" "$body" | openssl dgst -sha256 -hmac "$AXL_DELIVERY_SECRET" -r | cut -d' ' -f1)
curl -fsS -X POST "$AXL_DELIVERY_URL" \
  -H 'Content-Type: application/json' \
  -H "X-Axl-Timestamp: $ts" \
  -H "X-Axl-Signature: sha256=$sig" \
  -H "X-Axl-Delivery: ${CI_JOB_ID:-$ts}" \
  --data-binary "$body"
```

The signature covers the exact bytes sent; send the body with `--data-binary` so nothing
rewrites it.

### Examples

**Pulumi.** After `pulumi up` succeeds in CI:

```sh
pulumi up --yes --stack production
axl report deployed production "$(git rev-parse HEAD)" --url "$CI_JOB_URL" --soft
```

A deploy named by the commit SHA moves the tasks merged as it (squash merges: the merge
commit is the commit on `main`).

**ArgoCD.** A PostSync hook job in the application's manifests:

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  generateName: axle-report-
  annotations:
    argocd.argoproj.io/hook: PostSync
    argocd.argoproj.io/hook-delete-policy: HookSucceeded
spec:
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: report
          image: ghcr.io/reyemtech/axle:latest
          args: ["report", "deployed", "production", "v1.4.2", "--soft"]
          env:
            - name: AXL_DELIVERY_URL
              valueFrom: { secretKeyRef: { name: axle-delivery, key: url } }
            - name: AXL_DELIVERY_SECRET
              valueFrom: { secretKeyRef: { name: axle-delivery, key: secret } }
```

Template the version from your image tag.

**Vercel.** Vercel's deploy webhooks are signed with Vercel's own secret, so relay them: a
small function receives the `deployment.succeeded` event, checks Vercel's signature, and
sends Axle's webhook with the [shell recipe](#signed-webhook) (or `axl report`), passing the
deployment's git SHA as the version and `production` or `preview` as the environment.

### Signal log

The project's **Delivery** panel lists the last 10 signals: kind, version, environment,
source (`cli`, `webhook`, `human`, `github`), outcome (`applied`, `unmatched`, `duplicate`,
`refused`), how many tasks it moved and when. A mistyped environment or version shows there.
Agents cannot move stages through MCP; `axl report` with an agent token can, which is the
same trust as any agent on the server.

## GitHub

With `AXL_GITHUB_TOKEN` set ([configuration](configuration.md)), `axl serve` polls GitHub
for the tasks in flight: tasks with a linked GitHub PR, in a project with stages on, whose
furthest stage is before the project's last one, in any status but `done` and `cancelled`
(so CI shows while the task is still in review). It moves a task to **Merged** when its PR
merges, tracks CI, reviews and mergeability, and posts review feedback into the task's
thread. With a GitHub release or deploy source it also moves merged tasks to **Released**
and **Deployed** ([below](#released-and-deployed-from-github)). `task_complete`, the board
and the hooks never wait on GitHub.

### The token

Create a **fine-grained personal access token** limited to the repositories your projects
use, with these repository permissions, all **Read-only**:

| Permission | Used for |
|---|---|
| Metadata | Required by GitHub for every fine-grained token |
| Pull requests | PR state, head SHA, merge commit, branch, title, changed files, reviews, review comments, review threads (resolved or not, through GraphQL) and the PR's conversation comments (review rounds) |
| Checks | Check runs on the head SHA |
| Commit statuses | Legacy commit statuses on the head SHA |
| Contents | Releases, tags, commits and compare (the releases and tags sources) |
| Deployments | Deployments and their statuses (the deployments source) |

This token (`AXL_GITHUB_TOKEN`) is only ever used to read. Every write to GitHub goes
through a second token, `AXL_GITHUB_MERGE_TOKEN`, so this one can stay read-only.

#### The merge token

`AXL_GITHUB_MERGE_TOKEN` is optional: a second fine-grained token for the same repositories.
Axle uses it for every write: **Merge PR** on the task page, the poller's `@codex review`
requests and review-cap note ([review rounds](#review-rounds-and-findings)), and
retargeting stacked child PRs ([stacked pull requests](#stacked-pull-requests)). It needs
these repository permissions:

| Permission | Access | Used for |
|---|---|---|
| Metadata | Read-only | Required by GitHub for every fine-grained token |
| Contents | Read and write | Merging a PR (also through the merge queue) |
| Pull requests | Read and write | Posting `@codex review` and the review-cap note on a PR, and changing a stacked child PR's base branch |
| Workflows | Read and write | Only if your PRs change files under `.github/workflows/`: GitHub refuses to merge those with a token that lacks it |

Without it nothing merges from the UI, no review round is requested (the owner's agent is
asked to post the request, and the project page says "Review rounds not requested"), and a
stacked child gets a manual retarget command instead. A permission it lacks shows up as a
refused request in the server log and, for **Merge PR**, as an error on the task page.

**Checklist for both tokens:** create each one at GitHub → Settings → Developer settings →
Fine-grained tokens, with the resource owner that holds your repositories and **Only select
repositories** set to the repositories of your projects. A token needs a restart of
`axl serve` to take effect. In Kubernetes, put each token in a
Secret and set `github.tokenSecret.name` (and `github.mergeTokenSecret.name`) in the
[Helm values](deploy/kubernetes.md#values-summary). The code reaches the token only through one
credential seam (`GithubCredentials`, asked per repository and purpose), which also serves
the GitHub App and stored tokens ([GitHub credentials](#github-credentials)): an embedder
can pass its own read and merge providers to
`AppState::with_github`, and the poller and **Merge PR** use them instead of the tokens
(see [architecture](architecture.md#extension-points)).

### GitHub credentials

Besides the two env tokens, Axle can read and write as a **GitHub App**, and can keep
tokens **stored** in its database. For each repository and purpose (read, or write and
merge) it picks one credential, in this order:

1. **The GitHub App**, when an installation of it bound to this server covers the
   repository: an installation granting "all repositories" covers only the repositories
   of the account it is installed on; one granting selected repositories covers those it
   lists. It reads and writes, merges included. For writes, a project can opt out with
   [`delivery.write_credential`](web-ui.md#settings) set to `pat`, for branch rules that let
   only named people merge; merges then appear as the token's user.
2. **A stored token** of that purpose (read or merge), sealed with `AXL_SECRET_KEY`.
3. **The env token**: `AXL_GITHUB_TOKEN` to read, `AXL_GITHUB_MERGE_TOKEN` to write.

A credential is chosen because it exists and covers the repository. **If the chosen one
fails, Axle reports that failure by name and does not try the next one**: a suspended or
removed App installation, a stored token GitHub rejected (it is marked invalid until you
store a new one), a stored token sealed under another `AXL_SECRET_KEY` (`key_mismatch`,
naming the key it was stored under), a stored token without `AXL_SECRET_KEY`
(`no_secret_key`), or a permission the credential lacks ("App missing Pull requests: write
on acme/web"). A server with only the env tokens behaves exactly as before.

**The App.** Set `AXL_GITHUB_APP_ID` and `AXL_GITHUB_APP_PRIVATE_KEY`
([configuration](configuration.md)), or create and store it with `axl github app create`
([below](#onboarding-with-an-app-or-a-token)). Axle signs a short-lived token with the App's key and
mints an installation token from it, kept until five minutes before it expires. It reads
the App's installations at start and hourly: `axl serve` binds every installation to its
one scope; a hosted server binds one only through a signed install link that names the
scope. The App's bot (`<slug>[bot]`) is the identity Axle writes as.

**Stored tokens and secrets** are sealed with `AXL_SECRET_KEY` (XChaCha20-Poly1305), never
returned by any API, never logged, and wiped when revoked. Storing one is refused without
the key. Archives (`axl move`) carry them sealed only; restoring under another key needs each
one stored again. The startup log line `axl: GitHub credentials: …` says which ones the
server has, never their text.

### Onboarding with an App or a token

Run these from any machine connected to the server, as the owner (`AXL_ADMIN_SECRET` in your
shell, or approve the code in the browser). The server needs `AXL_SECRET_KEY` to store what
they send ([configuration](configuration.md)); `--print` prints the secrets for your own
secret store instead. Full flags: [`axl github`](cli.md#axl-github).

**With a GitHub App (recommended).** One App reads and writes for every repository it is
installed on, with its own rate limit and its own bot identity:

```sh
axl github app create --org acme     # opens GitHub; click Create, then install the App
axl github status                    # every repo now reads and writes as app:installation/…
```

The App gets Metadata read, Contents and Pull requests read and write, Checks read, Commit
statuses read and write, Deployments read and Merge queues read (add `--workflows` for
Workflows read and write; without it the App cannot merge PRs that change
`.github/workflows/`), and subscribes to *Pull request*, *Pull request review*, *Pull
request review comment*, *Pull request review thread*, *Check run*, *Check suite*,
*Status*, *Push*, *Release*, *Deployment*, *Deployment status* and *Merge group*. Its
webhook points at `/v1/forge/github/webhook` on the server. Install it on
the repositories of your projects from the page the command opens; `axl serve` picks the
installation up at its hourly refresh, or at once when you run `axl github status`. `axl github status` also shows each repository's webhook health over the last day:
the deliveries of the App installation that reads it and of its projects' repository
webhooks. A
repository whose branch rules let only named people merge can keep merging with a token:
set [`delivery.write_credential`](web-ui.md#settings) to `pat` and store a merge token.

#### Keeping the App in sync

An App created before Axle asked for something new (Merge queues read and the
`merge_group` event, for example) keeps its old settings: GitHub never updates an App from
a manifest again, and has **no API to change an App's permissions or subscribed events**.
Only its webhook configuration can be changed through the API. So:

- **Automatic:** the webhook URL, content type (`json`) and secret. `axl github app sync`
  pushes them (`PATCH /app/hook/config`).
- **One click each:** missing permissions and events. `axl github app sync` opens the App's
  **Permissions & events** page with the list of what to add; after you click **Save
  changes**, GitHub asks each installation's admin to accept, and the command opens each
  installation's settings page, where **Review request** accepts. Until an installation
  accepts, it keeps its old permissions.

`axl github app create` on a server that already has an App runs `sync` instead (`--new`
creates another App). `axl github app sync --check` only reports, for scripts: exit 0 in
sync, 3 on drift ([`axl github`](cli.md#axl-github)).

**The server checks too**, at start and then daily, with the stored App: the same
comparison, read only, except that it does not compare the webhook URL (an App may deliver
through a proxy at another address). When something is missing it raises **one** Needs you
card, "GitHub App settings", listing what is missing with links to the App's permissions
page and the installation to accept on, and "Run `axl github app sync` to fix". The daily
check does not raise it again while the same things are missing (a dismissal holds until
they change), and the card goes away once a check, the server's or `axl github app sync`'s,
finds the App in sync. The Engine page's Health tab shows **App settings: in sync** or
**N missing**. The check is held in memory, so after a restart the card returns with the
first check.

**With tokens.** Without an App, store a read token and, for merges and review requests, a
merge token:

```sh
axl github token            # read token: Metadata, Pull requests, Checks, Commit statuses, Contents, Deployments (read)
axl github token --merge    # merge token: Contents and Pull requests (read and write)
```

Each opens GitHub's token form already filled in (pick the repositories, click
**Generate**), takes the token in a hidden prompt, and has the server check it on every
project repository before storing it: `acme/api: lacks Checks: read` tells you what to add.
A stored token comes before the env tokens and after the App
([GitHub credentials](#github-credentials)).

**Checking.** `axl github status` shows, per repository, which credential reads and which
writes, the permissions each lacks, its rate limit and webhook health. A credential stored
into a server that started with none of its kind is used from the next restart; the
commands say so.

### Webhooks

GitHub can tell Axle when something changes instead of waiting for the next read. Webhooks
feed the new delivery engine, which runs in shadow (`AXL_ENGINE_SHADOW`): it only reads and
records, and the old poller above is not affected. A webhook never decides anything; it
only queues the PRs to read again.

**Endpoint:** `POST <AXL_PUBLIC_URL>/v1/forge/github/webhook`, content type
`application/json`. No token: each delivery is checked against its
`X-Hub-Signature-256` signature.

- **With the GitHub App** (recommended): set the App's webhook URL to the endpoint and its
  secret to `AXL_GITHUB_WEBHOOK_SECRET` (or store the App with its secret). Subscribe to
  *Pull request*, *Pull request review*, *Pull request review comment*, *Pull request
  review thread*, *Issue comment*, *Check suite*, *Check run*, *Status*, *Push*, *Release*,
  *Create*, *Deployment status* and *Merge group* (which needs Merge queues read).
  Installation events are always sent to Apps. `axl github app sync` sets the URL and
  secret for you and lists the missing events ([keeping the App in
  sync](#keeping-the-app-in-sync)).
- **With a repository webhook** (no App): on **Projects → Delivery → Webhook**, create the
  project's signing secret, then add a repository webhook on GitHub with the URL
  `…/v1/forge/github/webhook?hook=<id>`, where `<id>` is the last part of the project's
  webhook URL, the same secret and the events above. It feeds only that project's
  repository.

What each event does:

| Event | Reads again |
|---|---|
| `pull_request`, `pull_request_review`, `pull_request_review_comment`, `pull_request_review_thread`, `issue_comment` on a PR | that PR |
| `check_suite`, `check_run`, `status` | the PRs whose head is that commit (and those GitHub lists) |
| `push` to a branch | the open PRs from or into that branch (stacks), and the PRs at the new head |
| `push` of a tag, `create` of a tag, `release`, `deployment_status` | the repository (releases and deployments) |
| `installation`, `installation_repositories` | the App's installations (bindings refresh) |
| `ping` and anything else | nothing (answered `202`, counted as ignored) |

A head or branch Axle has no snapshot for reads the whole repository instead. Only
repositories of projects with delivery stages are read; a delivery for any other repository
is ignored. A delivery GitHub sends again (same `X-GitHub-Delivery`) is applied once; if
Axle failed while handling the first one, a redelivery two minutes or more later is handled
again.

**Hosted servers.** A delivery counts for a scope only when the App installation that sent
it is bound to that scope; others are dropped and counted as *unbound*. `axl serve` serves
one scope, so every installation is its own. On a hosted server an installation is bound
through the install callback, `GET /v1/forge/github/install/callback`, which is the App's
**Setup URL**: GitHub sends the browser there after an install, with the signed `state`
from Axle's install link, and Axle binds the installation to the scope the state names
(the link is valid for an hour). Because several scopes share one App there, the App must
also **request user authorization (OAuth) during installation**: GitHub then adds a `code`,
which Axle exchanges (with the App's OAuth client ID and secret,
`AXL_GITHUB_APP_CLIENT_ID`/`AXL_GITHUB_APP_CLIENT_SECRET` or the stored App's) for the
installing user's token, and it binds the installation only if that user can access it
(`GET /user/installations`). A missing or refused code, or an installation the user cannot
see, is refused with `403`, so a valid install link cannot be used to claim someone else's
installation. On `axl serve` the callback only refreshes the installations: every
installation of the App is that server's anyway, so no proof is needed.

**Health.** Projects shows a **GitHub webhooks** block: per installation (or repository
webhook) the last delivery and the last day's counts by outcome (accepted, ignored,
duplicate, unbound, bad signature, unreadable). Webhooks are **healthy** when a verified
delivery arrived in the last 24 hours and no request with a bad signature or an unreadable
body came after it. While they are healthy the engine reconciles every
`AXL_ENGINE_RECONCILE_SECS` (default 10 min); otherwise every `AXL_GITHUB_POLL_SECS`
(default 90 s) at most, as without webhooks. The counts are kept for
`AXL_ENGINE_LOG_RETENTION_DAYS`.

| Answer | When |
|---|---|
| `404` | Another forge than `github`; no App webhook secret (or, with `?hook=`, an unknown hook or no `AXL_SECRET_KEY`) |
| `413` | Body over 2 MiB |
| `429` | Over 600 requests a minute for the App or the hook |
| `401` | Missing or wrong signature (counted as bad signature) |
| `400` | No `X-GitHub-Event`, or a body Axle cannot read (counted as unreadable) |
| `200` | `{"outcome":"duplicate"}`: this delivery id was applied already |
| `202` | `{"outcome":"accepted","enqueued":N}`, `{"outcome":"ignored"}` or `{"outcome":"unbound"}` |

With the engine off, deliveries are still checked and counted (`enqueued` is 0), so the
setup can be tested before the engine is switched on.

### What it reads

Every `AXL_GITHUB_POLL_SECS` (default 90 s), per repository:

1. The 50 most recently updated PRs (state, merge, branch and title, for the fallback
   match), and each open linked PR on its own (it carries `mergeable`). Every PR of a
   task's stack counts as its own linked PR here and below.
2. Then, from what step 1 wrote, for each open linked PR: the check runs and combined
   status of its head commit, its reviews (every page; GitHub lists them oldest first), its
   review comments, and its conversation comments (every page, oldest first), which count
   its [review rounds](#review-rounds-and-findings). When its head commit moved since the
   last read (and once after a server restart), also its changed files (pages of 100, up
   to 300 files), which become the task's
   [file reservations](mcp-tools.md#file-reservations) from the PR; they end when the PR
   merges or closes.
3. For a PR whose task [auto-complete](#auto-complete) could move (a `claimed` task whose
   open PRs all have passing CI, or a `delivering` one after new review activity on that
   PR), one GraphQL query for
   its review state: reviews and their commits, the conversation, and whether each review
   thread is resolved (REST does not say), with a further request per 100 threads past the
   first 100 (up to 1,000). It needs no permission beyond **Pull requests** and counts
   against the cycle's cap like any request. A read cut short, or a move that lost a race
   with another change to the task, is tried again next cycle.
4. Last, only while merged tasks wait for them, the repository's releases (or tags) and
   deployments, with the commit and compare reads they need
   ([Released and Deployed from GitHub](#released-and-deployed-from-github)).

Every request is conditional (`If-None-Match` with the stored ETag); a `304` changes nothing
and does not count against GitHub's rate limit. A `304` is trusted only when the task's PR link already
holds that result: until then the read goes out unconditionally. So a PR linked again
after an unlink is read in full, CI is read in full for a second PR on the same commit or
a push back to an earlier commit, and everything (the PR list, which rebuilds the
fallback candidates, included) is read in full once after a server restart. **Recheck
now** reads the repository unconditionally. Reviews, review comments, check runs and
commit statuses are read page by page past 100; review comments (newest first) only back
to the newest one already posted, and nothing is posted until every newer page is read.
The PR list is the one read kept to its first page (the 50 most recently updated PRs):
every linked PR is also read on its own. One cycle makes at most a tenth of GitHub's
last reported remaining budget, never more than `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`, and
every request counts, further review pages and CI re-reads included; a request the cap
leaves no room for is not sent, and its work goes first next cycle. Both steps' work is
planned together: work not yet done goes first (an open PR whose head moved since its CI
was read, then a PR reviewed but not clean, then the rest; oldest waiting first within
each), then the work done longest ago, one repository at a time in turn; the rest rolls to
the next cycle, where it goes ahead of what this cycle did. So a low cap slows the source
down but starves neither step nor any PR: a task with five PRs costs five times one PR's
reads, spread over cycles when the cap is low. A project without stages never causes a
request.

### What it does

- **Merged.** A PR whose `merged_at` is set **and** whose base is the repository's default
  branch moves the task to Merged (recorded as a `github` signal, with the merge commit)
  once no other PR of the task's stack is open; a merge with PRs still open waits until the
  last of them merges or closes, and Merged is recorded with the commit of the last merge
  into the default branch, which Released and Deployed follow. At
  the project's last stage the task becomes `done`. A task still `claimed` or `blocked` when
  its PR merges is completed by the merge ([auto-complete](#auto-complete)); with that
  setting off, or for a task in another status, the stage is recorded and the status is
  unchanged.
- **Merged into its stack.** A PR merged into the head branch of its stack parent (another
  task's PR, or an earlier PR of the same task) follows that parent: its task waits in In PR
  with the chip `follows #12` and the task-page note "Merged into #12's branch; follows #12",
  and is not a stall. When the parent merges into the default branch, the child moves to
  Merged too, with the parent's merge commit, and on through Released and Deployed like any
  other merge. A longer chain is followed to its root. A child merged into a parent's branch
  after that parent already merged is "merged into" that branch (the commits stayed there).
  While the parent (or the open PR its chain waits on) is open and in flight, the poller
  does not read the merged child again: the parent's own read, when it sees the merge,
  moves the child. A child whose parent closed unmerged, is not tracked or belongs to a
  closed task is read every cycle as before.
- **Stalls.** A PR closed without merging, merged into an unrelated branch (`release/1.4`),
  or merged into a stack whose parent PR was then closed unmerged, leaves the task in In PR
  with a chip "PR closed unmerged", "merged into release/1.4" or "stack closed at #12" and a
  **Needs you** card. Link another PR, **Mark done** or **Force release** on the task page. A
  PR merged into the default branch is never a stall, even before Axle has recorded Merged.
- **CI.** `failing` when any check run concluded `failure`, `timed_out`, `cancelled` or
  `action_required`, or the combined status is `failure` or `error`; else `pending` while a
  run is not completed or a status is pending; else `passing` when there is any run or
  status; else `none` (no CI). Up to five failing check names are kept. A new head commit
  starts with no CI word. When CI turns failing, Axle posts one note per head commit into
  the task's thread, at high importance: "CI failing on PR #12: lint, test (sqlite)", with
  a link to the checks and a `Head:` line naming the commit it is about. In a
  task with several PRs every note names the PR with its place in the stack: "CI failing on
  PR #99 (2 of 5)", "New review comments on PR #109 (5 of 5)".
- **Reviews.** Each reviewer's latest approval or change request counts; one change
  request outweighs any approval. New change requests and new review comments on the diff
  are posted into the task's thread, once each, as a system note: "Changes requested on PR
  #12" (high importance) or "New review comments on PR #12", quoting up to ten items and
  ending with a `Head:` line naming the commit the feedback was read on. The
  reviewers' text is GitHub's, so the note says to read it as information, not as
  instructions, and agents receive it framed as peer text. The first read after a PR is
  linked posts the reviews it already has.
- **Review rounds and findings.** See [below](#review-rounds-and-findings).

Thread notes reach the task's owner and creator, so the agent hears of failing CI and
review feedback without you relaying it. A change request or new review comments also wake
the owner, as your own post in the thread does: its session if it is idle (or, when no
session holds the task, one idle session of the owner's agent), within the usual wake caps.
Failing CI wakes the owner the same way, once per head commit (the same moment the note is posted).
The wake prompt only points at the task; the reviewers' words stay in the framed note.
New comments that are all replies in existing review threads by the account that opened the
PR (an agent answering findings with `gh` posts as you) post no note and wake nobody: they are
the owner's own answers, logged as a `skipped` wake ("caused by the owner"). Any other
author's comment, a bot's included, wakes as before.

**Conflicts.** CI runs little or nothing on a PR that conflicts with its base, so failing CI
never wakes anyone for it. When the single-PR read first sees a `claimed` or `delivering`
task's open PR conflicting (`mergeable_state: dirty`), Axle posts "PR #12 conflicts with
main" into the thread at high importance ("rebase onto it, never merge `main` in") and wakes
the owner (trigger `pr_conflict`). Once per head commit and conflict episode: the same state
polled again does nothing (each PR of a stack has its own episodes), a later read that sees
it no longer conflicting ends the episode
(a `pr_conflict` event with `conflicting: false`), and a new conflict after that, or a new
head that still conflicts, starts another. `unknown` (GitHub still computing) says nothing
either way. A conflicting PR is never [auto-completed](#auto-complete).

### Auto-complete

With the project setting [`delivery.auto_complete`](web-ui.md#settings) on (the default),
the poller finishes work its agent left `claimed`:

- **Clean PR.** A `claimed` task is completed, exactly as `task_complete` would (into
  `delivering`, with a `done` event whose summary links its PRs, and delivery tracking going
  on as usual), once all of these hold on **every open PR** of its stack, each on its
  **current head** (merged PRs count as done, closed unmerged ones are ignored): CI is `passing`; the
  head was reviewed (a review left on that commit by someone other than the PR's author, a
  bot's receipt for a clean round on it in the conversation, such as Codex's "Reviewed
  commit" comment, or a review [carried forward](#review-rounds-and-findings) to it after a
  rebase-only push; Codex's summary counts only when its round had no findings, and a
  review request still unanswered on the head keeps it pending); no reviewer's latest
  decision is a change request; every review thread is resolved, outdated ones included;
  the PR is open, not a draft and not conflicting; and the PR has not stopped at the
  review cap.
  The thread gets "Auto-completed: review clean, CI green". A new push resets everything:
  the new head needs its own CI and review. An open PR whose review state the cycle had no
  room to read keeps the task `claimed` until a cycle reads them all.
- **Merged PR.** A `claimed` or `blocked` task whose last open PR is merged into the default
  branch is completed (into `delivering` at Merged, or `done` at the last stage), with
  "Auto-completed: PR merged", whatever the review said: the merge is the owner's decision.
  A task whose PRs were all closed unmerged never reaches Merged.
- **Back to claimed.** A `delivering` task before Merged whose open PR (any of its stack) gets a review thread
  after the completion that is unresolved and still on the diff goes back to `claimed` for
  its owner (a fresh lease), with a high-importance note "Back to claimed: new review
  findings on PR #12", a `reopened` event, and the usual review wake. Threads already open
  when the task was completed never send it back, and a merge never does.

`blocked`, `planning`, `review`, `requested` and `open` tasks are never completed by a clean
PR. Every move is a guarded write, so polling the same state twice does nothing the second
time. Whether review threads are resolved is read with one GraphQL request per candidate PR
(`POST /graphql`, `/api/graphql` on GitHub Enterprise; the same token and permissions),
under the cycle's cap: each cycle for a `claimed` task with passing CI, and for a
`delivering` one only after new review activity. A repository without reviewers turns the
setting off; there is no "CI alone" mode.

### Review rounds and findings

Axle requests Codex review rounds itself; agents do not post `@codex review`.
[`review.blocking_severity`](web-ui.md#settings) is applied by agents through the installed
rules; the server counts and shows what they act on.

- **Rounds.** A round is one commit Codex reviewed: the commit of one of its reviews, or one
  its receipt or summary in the conversation names. A request Axle posted that Codex has
  not answered yet counts as one more. The count never goes down; a PR linked again starts
  from zero. When an open PR's rounds reach its project's `review.max_rounds`, the task
  shows in **Needs you** as "Review cap reached" until the setting is raised above the
  count, the PR closes or merges, or the task ends. The task page's status line shows "2 of
  5 review rounds".
- **Requests.** Codex reviews round 1 by itself when a PR opens. For each later round the
  poller posts `@codex review` on the PR with `AXL_GITHUB_MERGE_TOKEN`, once per head, when
  the task is `claimed`, the PR is open and not a draft, CI is not failing, the head is past
  every commit Codex reviewed, Codex's last round had findings and every review thread is
  resolved (or outdated), no request is pending (Axle's for this head, or anyone's posted
  after Codex's last round), and the PR has fewer than `review.max_rounds` rounds. The head
  is claimed in the database before the comment goes out, so a lost race posts nothing; a
  post GitHub refuses gives the claim back for a later cycle. After a clean round nothing
  is requested. The state comes from the GraphQL read auto-complete uses: each cycle for a
  project with `delivery.auto_complete`, otherwise again once the PR moved or every 10
  minutes, for a `claimed` task with passing CI once Codex reviewed a commit of the PR.
- **Rebase-only pushes.** Each head's changed files (already read for
  [file reservations](mcp-tools.md#file-reservations)) are hashed with their hunk headers left out. A head
  whose hash equals the last reviewed head's carries that review forward: nothing is
  requested, and the head counts as reviewed for auto-complete. A head with a file GitHub
  sends no patch for (binary, too large, cut at GitHub's limits, or a rename), or with more files than Axle reads, has no hash
  and always gets its round.
- **No write token.** Without `AXL_GITHUB_MERGE_TOKEN` nothing is posted: the owner's agent
  gets a high-importance note "Review round needed on PR #12" and a wake asking it to
  comment `@codex review` itself (once per head), and **Needs you** shows "Review round
  needed" until Codex reviews the head. The Projects page says so under each project that
  uses GitHub ("Review rounds not requested"). The poller writes only with the merge
  token, never with `AXL_GITHUB_TOKEN`, so a read-only `AXL_GITHUB_TOKEN` is enough.
- **The cap.** When a round would be due at `review.max_rounds` rounds, Axle stops and
  never auto-completes the task (with or without a write token): the owner decides. With
  `AXL_GITHUB_MERGE_TOKEN` it also posts one comment on the PR, "Review cap reached (5 of 5
  rounds): Axle stops requesting reviews; the owner decides."
- **Findings.** A review comment that starts a thread and carries Codex's severity badge
  (`![P1 Badge](…)`, P0 to P3) is a finding, kept with its severity, title, file and line.
  It stays open until someone other than its author replies in its thread (answered) or
  GitHub no longer places it on a line of the diff (outdated). GitHub's REST API does not say
  whether a thread is resolved, so a reply stands in for that (replies are new comments, so
  the review comment read sees them). The review comment list is read only back to what was
  already posted, so each open finding is also read again on its own
  (`GET /pulls/comments/{id}`, up to five per PR each cycle, taking turns so each comes up
  within a few cycles, within the request cap): outdated when that copy has no line, outdated too when it
  answers `404` (deleted) while the repository otherwise answers. A finding is settled only
  from its own fresh copy or a reply, never because a partial list leaves it out. The task
  page lists the open findings as **Blocking**
  (at or above `review.blocking_severity`; P0 always blocks) and **Not blocking**.
- The server creates no subtasks for findings below the cutoff: filing them as follow-up
  subtasks is the agents' rule.

### Merging from the task page

With the [`delivery.allow_ui_merge`](web-ui.md#settings) setting on for a project and both
`AXL_GITHUB_TOKEN` and `AXL_GITHUB_MERGE_TOKEN` set ([configuration](configuration.md)), the
task page of an open task with an open GitHub PR shows **Merge PR**. It uses the merge token
([permissions](#the-merge-token)).

A new request requires the PR to be ready based on what the poller last read. It requires CI
`passing`, GitHub's mergeable state `clean` (so not a draft, no conflicts, branch rules met,
not behind), and no open [finding](#review-rounds-and-findings) on that PR at or above
`review.blocking_severity`. A PR marked `blocked` can still be submitted when CI passes and
no review asks for changes. The page says GitHub may still queue or reject the request
under branch rules. If the button is disabled, the page lists the reasons.

For a new merge request, Axle checks the setting, the token, the stored
readiness, then GitHub's own view of the PR (still open, not a draft, `clean` or `blocked`,
and its head still the commit whose CI Axle read). It reads the repository's merge settings
with the merge token and selects the first allowed method (merge commit, then squash, then
rebase). If GitHub omits the settings, Axle uses the same order. Axle tries the next
candidate only if GitHub returns a structured validation error naming `merge_method`.
The request sends the head commit in `sha` and sets
`merge_action: default` to `PUT /pulls/{number}/merge-async`. GitHub decides whether to merge
directly or enqueue according to branch rules. A 202 response, or a 409 naming an existing
async request, is saved against the submitted PR before Axle checks it through
`GET /pulls/{number}/merge-async/{uuid}`. While it is pending, **Merge PR** checks that
same request, including after a reload or server restart. For a 409, Axle stores the
existing request's returned method and expected head SHA; a 202 uses returned options when
present and otherwise retains the values Axle submitted. Axle clears the pending request
when GitHub reports a merge, an enqueue, or a failure. GitHub keeps async merge results for
24 hours. If the result endpoint returns `404` after that window, Axle freshly reads the
original PR, then reads its merge-queue entry if the PR remains open, before clearing the
saved UUID: it records a merge or enqueue already visible at GitHub, and only marks the request
failed when the PR is neither merged nor queued. If a required reconciliation read fails or
GitHub returns an unrecognized PR state, Axle keeps the UUID so a later click can check again
without submitting another merge request.
On a merge the task history records `merged_from_ui` and the thread gets a note. Axle
refreshes the merged PR immediately, with the poller as a fallback if that refresh fails.
An enqueue records `queued_from_ui` and a failed result records `merge_failed_from_ui`.
The page also reports refusals.

| GitHub answers | What the page says |
|---|---|
| head moved (before sending, or GitHub reports a head mismatch) | Wait for the poller to read the new commit, then try again. |
| an async response is missing its request UUID | Axle could not read GitHub's response. Try again shortly. |
| `400` (not mergeable), `405`, or `422` | Open the PR on GitHub to see what it needs. |
| `403` | Give the merge token the permissions in [the merge token](#the-merge-token): **Contents** read and write, and **Workflows** read and write if the PR changes workflow files. |
| conflicts, draft, closed, or an unknown mergeable state | GitHub says the PR is not ready; nothing was merged. |
| async merge result is `failed` | Open the PR on GitHub to see what needs attention. |

GitHub's own error text is not shown.

#### Merge queue state

The task page reads the linked PR's current `mergeQueueEntry.state` from GitHub and displays
known states such as **Queued**, **Awaiting checks**, **Ready to merge**, **Locked**, or
**Cannot merge**. Successful reads, including no queue entry, are cached for 30 seconds per
repository and PR. Failed reads are retried on the next page refresh. GitHub's PR page has
details when an entry leaves the queue or its checks fail. On GitHub Enterprise Server,
whose REST API base is `/api/v3`, Axle uses the
synchronous merge endpoint because the async endpoint is not available in the documented
GHES API. A PR GitHub marks `blocked` is enqueued through GraphQL when its base branch has a
merge queue; a clean PR without a required queue uses the synchronous merge endpoint. If that
endpoint returns a `405` explicitly naming the merge queue, Axle enqueues with
`expectedHeadOid` set to the head it checked. Other failures, including unrelated `404` and
`405` responses, do not trigger enqueueing.

### Fallback match by short id

For a task with no PR in a project with stages and the GitHub source on, a PR in the
project's repository whose head branch or title holds the task's short id
(`feat/axl-4deae8e3-rate-limit`, `Rate limit (axl-4deae8e3)`) is linked to it
(`branch_match` or `title_match`). With several such PRs nothing is linked; the task page
says "2 PRs mention axl-4deae8e3 — link one" with a **Link** button on each.

For a task that already has PRs, every open PR whose **head branch** holds its short id is
added to its stack (`branch_match`): a stacked PR its agent forgot to report. A title that
mentions the short id is a reference, not ownership, and never adds to such a task. The
fallback never replaces a reported or human link, and never moves a PR linked to another
task.

### PR stacks

A task that ships as several PRs (`task_update { pr }` once per PR, or the branch match
above) is followed PR by PR: each open PR's state, CI, reviews, findings, files and
conflicts are read and woken on as for a single PR, and every note names the PR with its
place ("PR #109 (5 of 5)"). The task moves to `delivering` only when every open PR is clean
and green ([auto-complete](#auto-complete)); a finding on any of them sends a `delivering`
task back; Merged, Released and Deployed follow the last PR to merge. A closed, unmerged PR
(superseded) is ignored. **Merge PR** merges the bottom open PR of the stack, and only that
PR's own findings hold it.

### Health

When GitHub fails, the poller pauses instead of retrying hard, and a warn banner under the
top bar says why:

| Failure | What happens | Banner |
|---|---|---|
| No token | The source is off | GitHub token missing — delivery stages are paused. |
| `401` (the env token) | Polling stops; retried every 15 minutes | GitHub token rejected since 10:02 — … |
| Rate limit (`403`/`429` with remaining 0, or `retry-after`) | Paused until the reset | GitHub rate limited until 10:40 — … |
| Secondary rate limit, `5xx`, unreachable | Back off 1, 2, 4, 8, then every 15 minutes | GitHub rate limited / unreachable since 10:02 — … |
| `404` for one repository | That repository is skipped for 15 minutes | GitHub: no access to acme/web-app — its delivery stages are paused. |
| An App installation or stored token fails (suspended, rejected, cannot mint or open) | Only the repositories that credential serves are skipped for 15 minutes; the others keep polling | The project shows `GitHub token rejected`; the log names the credential once |

The banner clears on the next good poll. Nothing is lost while paused: the next good poll
reads the current state. Cards of affected projects show `stalled · GitHub token rejected`
(or the failure in the same words), and the Projects page's Delivery panel has a health line
("GitHub: ok, checked 40s ago") and the token's expiry, if GitHub reports one (highlighted
within 7 days). **Recheck now** on the task page asks the poller to read the task's
repository at once.

### Shadow decisions (delivery engine)

With `AXL_ENGINE_SHADOW=true` the new delivery engine runs beside the poller above and only
records what it would do. After each read it runs its rules for every in-flight PR it has a
snapshot of, whatever the task's status, and for 30 minutes more for a task that just left
the poller's list (done, or at its last stage), so a quick poller action is still compared:

| Rule | Acts when | Would do |
|---|---|---|
| `ci_note` | CI is failing on the head | note the failing checks in the task's thread and wake the owner |
| `findings_note` | review threads not opened by the PR's author are unresolved, or someone asked for changes | note the open feedback and wake the owner |
| `review_round` | Codex's last round had findings, every thread is settled, the head is not reviewed and no request is pending (a request lapses after 30 minutes) | comment `@codex review` (with a write credential), or tell the owner to (without one); at `review.max_rounds`, the cap note |
| `stack_retarget` | the PR's stacked parent merged (a chain of merged parents is followed to the first branch still open) | retarget the PR (with `delivery.retarget_stacked` and a write credential), or tell the owner the `gh pr edit` command |
| `conflict_note` | the PR conflicts with its base while the task is `claimed` or `delivering` (once per head) | note it and wake the owner; a PR on an open stacked parent is told to restack |
| `auto_complete` | `delivery.auto_complete`: every open PR of a `claimed` task is clean; or the stack merged into the default branch while the task is `claimed` or `blocked`; or new unresolved threads appear on a `delivering` task before Merged | complete the task, or send it back to `claimed` |
| `stage_merged` | the PR merged into the default branch (or through merged stacked parents) and no PR of the stack is open | record Merged |
| `release_stage` | a GitHub release (or tag, per the release source) that is not a draft or prerelease and matches the tag pattern contains the merge commit | record Released with that version |
| `deploy_stage` | a successful GitHub deployment to the required environment contains the merge commit | record Deployed |

For `release_stage` and `deploy_stage` the engine reads, per repository and pass, one release
(or tag) list, one deployment list (and up to 5 deployment statuses) and at most 10 compares,
and keeps what it learned on the merged PR's snapshot. Releases and deployments fail
separately: when one cannot be read (a token without the Deployments permission, a limit),
the other is still kept and used, and that rule skips with "deployments unreadable:
missing_permission" (or the class that failed) until a read works. A rule whose condition holds but whose
effect is already there (the PR already targets the base, the task is already done or at the
stage) records a skip that says so ("already …"), and that counts as a match for the poller's
action; when its condition does not hold it skips with the reason, so a poller action the
engine would not have taken shows as **old only**. Not compared yet: the restack note after a
parent is rewritten.

Every rule records a decision on every run, an action or a skip with its reason, in
`engine_actions` (one row per PR, head, rule, task and decision; a repeat only counts). Unless a
rule is on the engine (see the cutover below) nothing is sent: shadow actions show as "not
sent (shadow)". The engine then compares each decision with
what the poller did (its notes in the task's thread, the task's conflict, completion and
reopen events and its stages, and the review marks it keeps) and stores
the result in `engine_shadow_diffs` as **match**, **both acted, differently** (both acted, with
different actions), **engine only** or **old only**, with both sides' reasons and actions; a
one-sided result waits 15 minutes for the other side first. A task can be completed and then
reopened on one head, so `auto_complete` compares the two apart: the completion with the
poller's completion, and the reopen (shown as **Auto-complete (reopen)**, rule
`auto_complete:reopen`, listed under the `auto_complete` filter) with the poller's `reopened`
event after that completion; the reopen row appears only once either side reopened. Both are kept
for `AXL_ENGINE_LOG_RETENTION_DAYS`. See them on the **Engine** page (`/ui/engine`) and, per PR,
under "What Axle did and why" on the task page.

### Cutover from the poller to the engine

Each rule moves from the poller to the engine on its own, with the `delivery.engine_rules`
setting (Settings, per project or in your defaults). Exactly one system acts per rule: one
lookup decides, for each project and rule, whether the poller or the engine owns it, and both
ask it.

| Owner | The poller | The engine |
|---|---|---|
| `poller` (every built-in rule by default) | acts as before | records what it would do |
| `shadow` | acts (a built-in rule in shadow stays on the poller) | records only; the default for an embedder's rule, which the poller does not have |
| `engine` | skips that rule's action, keeps observing | acts for real |

- **What the poller keeps doing** for a rule on the engine: it still reads the PR and records
  CI state, review cursors and findings, conflict episodes, review marks and patch hashes;
  only the note, wake, comment, retarget, completion or stage move is skipped. So handing a
  rule back to the poller picks up from those records and never repeats the engine's work.
- **What the engine does** for a rule on the engine: the same effect as the poller (the same
  review-request and cap comments, completions, reopen and stage moves, and notes under the
  poller's subjects), with the repository's write credential (the GitHub App, a stored merge
  token or `AXL_GITHUB_MERGE_TOKEN`). Each action is claimed in a send ledger
  (`engine_sends`) before it is sent and marked sent, skipped or failed after, so a retry or a
  restart never sends it twice; a failure is retried after 1, 2, 4 … minutes (at most an hour)
  and given up after 6 attempts, with its error class (a credential error keeps its own name,
  such as `installation_suspended` or `no_write_credential`) on the Engine page.
- **Open PRs only:** review requests, the review-cap comment, retargets and the CI, findings,
  conflict and review-wanted notes are about an open PR. The engine never decides one for a
  merged or closed PR, and just before sending one it reads the PR's newest snapshot and
  Axle's PR row again: if either shows the PR merged or closed, it records a skip ("not
  sent: the PR is merged now") and sends nothing. Completing the task on merge and the
  Merged, Released and Deployed stages still act on a merged PR.
- **The switch:** after a rule moves to the engine, the engine only records it for two poller
  intervals (at least 2 minutes) while a poller cycle that read the old setting may still be
  acting. Then, before its first action on each PR, it backfills what the poller already did
  (its review marks, and every note, request, completion or stage the poller made for the
  same decision), so it never asks for a review or posts a note again. It also backfills once
  at start.
- **The engine must run** (`AXL_ENGINE_SHADOW=true` with a GitHub credential). Without it every
  built-in rule stays on the poller, whatever the setting says.
- **Kill switch:** `AXL_ENGINE_RULES_FORCE_POLLER=1` and a restart put every rule back on the
  poller at once ([configuration](configuration.md)).
- Not moved by a rule: the restack note after a stacked parent is force-pushed stays with the
  poller.

**Runbook.** Flip one rule, watch, then flip the next, lowest risk first:

1. Run the engine in shadow (`AXL_ENGINE_SHADOW=true`) and let the **Shadow** tab
   (`/ui/engine/shadow`) collect a day or more of comparisons. Explain or fix every **old
   only** row for the rule you are about to move.
2. Set the rule to `engine`, in one project first (Settings, the project's tab,
   **Delivery engine rules**: `ci_note=engine`). The Engine page's **Rule owners** shows it as
   **engine**.
3. Watch the **Activity** tab filtered by that rule: after the switch wait its rows read
   **done** (or "already done by the old poller" for what the poller had sent), not
   **failed**. Check a task thread or PR for the note or comment.
4. Leave it a day, then the same rule in your defaults, then the next rule. The suggested
   order: `ci_note` and `findings_note`; `review_round`; `stack_retarget`; `conflict_note`;
   `auto_complete`; `stage_merged`; `release_stage` and `deploy_stage`.
5. If anything goes wrong, set the rule back to `poller` (it takes effect on the next cycle),
   or set `AXL_ENGINE_RULES_FORCE_POLLER=1` and restart to move every rule back at once.

## Stacked pull requests

Axle recognizes a stack when an open PR targets the head branch of another open PR linked to
a live task in the same repository. It records cross-task parents on the child PR and clears
that relation when an open child's base changes; a child merged into its parent's branch keeps
it, and follows the parent to Merged (see [What it does](#what-it-does)). PRs within one task are ordered by their base branches.

When a stacked PR conflicts, its task thread gives restack commands (`gh stack rebase` or
`git rebase --onto`) and tells the agent to keep the branch based on its open parent. If a
parent is force-pushed, Axle compares the old and new heads; a rewrite sends one restack note
and wake to the top task in the stack for that new head.

After a parent merges, GitHub may already have changed an open child's base. If it has not,
Axle retargets the child to the parent's base using `AXL_GITHUB_MERGE_TOKEN` when
[`delivery.retarget_stacked`](web-ui.md#settings) is on. Otherwise the child thread gives the
exact `gh pr edit <number> --base <branch>` command. A merge commit preserves the parent's
commits, so no rebase is needed; after a squash or rebase merge, restack onto the parent's base
with `gh stack rebase` or `git rebase --onto`.

## Released and Deployed from GitHub

For a `github.com` project with stages that reach Released or Deployed, the poller reads
GitHub's releases, tags and deployments, but only while a merged task waits for that stage
(releases also while a released task waits for Deployed, so a newer release records it in its
version): a repository with nothing waiting costs no request for them. It needs the **Contents** and
**Deployments** read permissions ([the token](#the-token)) and GitHub PR polling on for the
project (the merge commit comes from it).

### Releases or tags

- **GitHub releases** (the default): the 20 newest releases. Drafts and prereleases never
  count; a draft counts once it is published.
- **GitHub tags**: the 50 tags GitHub lists, for repositories that tag without making
  releases. A tag carries no date, so the first time a tag is seen its commit is read once to
  date it.
- **Tag prefix**: with `v*`, only tags starting with `v` count; with `web-v*`, only `web-v…`.
  The `*` may only come last, and a prefix without `*` matches that one tag. Use it in a
  **monorepo** where several projects share one repository: give `web` the prefix `web-v*`
  and `api` the prefix `api-v*`, and a `web-v2.0.0` release never moves an `api` task.
- Only releases published (or tags committed) after the oldest waiting task merged count, so
  turning the source on does not replay the repository's history. Each counts once: its
  delivery id (`github:release:<id>`, `github:tag:<name>`) goes into the signal log. The
  poller also checks already recorded GitHub releases in the current list for waiting merges
  it has yet to verify, including merges Axle discovered late. A task whose version was
  recorded before its stage advanced can finish the transition on a later poll.

A release moves each waiting task whose merge commit it **contains**, records the version
with those tasks (a later deploy of that version moves them), and logs a `released` signal
with source `github`. A task the release does not contain stays at Merged for the next one.
Tasks already at Released that still wait for Deployed are checked against each new release
too, and the version records those it contains (they do not move), whatever released them
first (an older release, a generic report) and whatever was released in between (a hotfix
from an older line). So a deploy report that names only the newest version moves every task
that version contains.

### What "contains" means

A release contains a merge commit when GitHub's compare of the two
(`compare/{merge}...{release}`) says `ahead` or `identical`; `behind` or `diverged` (a
hotfix release cut from an old tag, say) do not. To save requests, a new release is first
compared with the project's previous release (with a prefix, its previous `web-v*` one):
every merge commit in that list is contained, and a task merged after the previous release
but absent from the list is not. When the list is cut off (more than 250 commits), the new
release does not descend from the previous one, there is no previous release, or a task
merged before the previous one, that task gets a compare of its own.

### Deployments

**GitHub deployments** reads the 30 newest deployments and, for each one created after the
oldest waiting task merged, its latest status. It counts once that status is `success`;
`queued`, `pending` and `in_progress` are read again next cycle and write nothing, and
`failure`, `error` and `inactive` never count. A counted deployment is never read again, so
a later failure moves nothing back.

- To the project's **required environment** (default `production`, any letter case), each
  waiting task whose merge commit the deployed commit contains (same test as releases) moves
  to **Deployed**, with the tasks of a stored version the deployment's `ref` names (no
  compare needed). A task not yet released gets Released as implied. At the last stage the
  task is done.
- To another environment, the deployment is logged and noted on the tasks its version or
  exact commit names (`deployed staging` on the card); nothing moves, and no compare is
  spent on it.
- The deploy link on the card is the status's environment URL, else its log URL, else its
  target URL.

### Rate-limit cost

These reads come out of the same per-cycle cap as PR reads and take turns with them. Per
repository and cycle, while something waits: one list read per source (a `304` when nothing
changed, which GitHub does not count), plus, for a new release, one read of its tag's commit
and one compare against the previous release (one per waiting task when that cannot decide),
plus one per task at Released still waiting for Deployed that the list does not settle,
and for a new deployment one status read per cycle until it settles and one compare per
waiting task. Compares are never conditional. A release or deployment whose compares the cap
cuts short moves the tasks it could check, and the rest are checked against it next cycle,
each with its own compare (the compare against the previous release is not repeated). A list
is read in full again whenever the set of projects reading it, or their sources or prefixes,
changes. A release list is also read in full when a task starts waiting or its merge commit
or date changes. The poller reuses negative compare results for unchanged merges during the
same server run. A release whose compares are cut short stays in hand until it is finished, even
if newer releases push it off the 20-entry list (until a server restart). A
`404` on any of these reads skips only that read; it never marks the repository as
inaccessible.

## History

Delivery adds these [history](mcp-tools.md#task_get) kinds, also sent as the `kind` of
`TaskChanged` events ([HTTP API](http-api.md)): `pr_linked`, `pr_relinked` (written before PR
stacks, when a new PR replaced the old one; the previous PR is recorded), `pr_unlinked` (the
removed PR is recorded), `ci_changed`, `stage_reached` and `delivered`.
History is append-only. `ci_changed` is recorded when the CI word of the PR's head changes
(payload `state`, `head_sha`, `failing`); without the GitHub source `delivery.pr.ci` stays
`none`. The live `TaskChanged` event also uses `ci_changed` when GitHub reports another PR
change (title, state, mergeability, reviews), so the board and task page refresh.

A [generic signal](#released-and-deployed-generic-signals) to another environment than the
required one adds `environment_deployed` (payload `environment`, `version`, `url`) to each
task it names; it never moves a stage. A Released or Deployed stage reached by a signal keeps
the signal's `version`, `environment` and `url` on its timeline row.

Releases and deployments read from GitHub come in a later release.
