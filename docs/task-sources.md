# GitHub Issue task sources

## Registry remote feeds

An approved registry `task-source` entry can provide a read-only JSON feed. Bind it to a
project with an enabled `project_task_sources` row using the registry entry name as `source`,
the endpoint's host as `host`, `trigger = "feed"`, and `config_json = {"url":"<entry source URL>"}`.
The URL pins the project binding to one feed when registries publish entries with the same
name. The binding is project-specific; the
entry must still be approved for that project at its exact current version and checksum.
Axle polls the endpoint only through the egress guard, and the entry must grant an exact
`net:<host>` permission. Redirects and private or tailnet addresses are refused. Feed polling
runs on non-web leader servers even when no GitHub credential is configured.

The endpoint returns a JSON object with an `items` array:

```json
{
  "items": [
    { "id": "build-481", "title": "Update the build image", "body": "Optional context", "url": "https://feed.example/items/build-481" }
  ]
}
```

Each item needs a stable nonempty `id` and `title`; `body` and `url` are optional. Item URLs
must be HTTPS on the permitted feed host. Stable IDs make repeated polls idempotent through
the existing scoped external-reference store. Axle treats title and body as untrusted text
and escapes them before displaying task context. If an item disappears from a later response,
Axle leaves its task and source link alone. The feed format is intentionally small JSON so
producers can expose a stable, paginated-by-server snapshot without Axle adopting a remote
workflow or interpreting feed text as instructions.

Project Sources turn matching GitHub Issues into Axle tasks. Open a project in **Projects** and configure its **Task sources** section. Sources are disabled until the repository and intake rule have been saved and validated.

## Configure intake

Choose a repository and one trigger. The repository starts as the project's own (`github.com/acme/web` is `acme/web`); a blank field saves that one, and a typed `owner/name` (another repository, or a monorepo's) wins. A local project has no default and needs one typed. The form shows only the fields the chosen trigger uses; a refused save comes back on the project page with the entered values and the reason beside the field it is about.

- **Issue label** imports open issues while the configured label is present. The default label is `axle`.
- **Projects v2 status** imports open issues currently in the configured project and status field value, commonly `Todo`.
- **Every new issue** (trigger `any`) imports every issue opened after the source was last saved, whatever its labels. Issues that were already open when the source was saved are not imported, so turning it on never pulls in a repository's backlog. Webhooks import new issues as they open; periodic reconciliation for this trigger only looks back over the last 7 days (issues updated since then, newest first), and when a busy repository fills its page cap it imports the issues it read and picks up the rest on a later pass.

## Standing jobs

A source can be bound to a standing job of the project (`project_task_sources.standing_job_id`). While the job is enabled, each task the source imports:

- gets the job's host and harness pin as its eligibility, so only a matching agent picks it up;
- records the job (`tasks.standing_job_id`), written in the same transaction as the task;
- carries the job's instructions after the untrusted issue content, under a `Standing job "<name>" instructions:` heading.

A disabled job routes nothing: tasks import with default eligibility and without its instructions. A job grants no permissions; it only names who handles the work. Saving the source's intake settings keeps its bound job.

The GitHub credential needs Issues read access to validate and import Issues, and Issues write access to post lifecycle comments and close completed Issues. Projects v2 intake also needs access to the selected project and status field. When a source is enabled, saving checks that the read credential can list the repository's Issues, then checks write access by the kind of write credential: for a GitHub App, the installation's stored grants must include Issues: write (no GitHub call; accept a new permission on GitHub and refresh it under **GitHub** in Settings); for a token, its role on the repository must be triage or higher. A role check cannot prove that a fine-grained token holds Issues: write; a missing write permission then appears as a retrying lifecycle effect when GitHub refuses the write. Each refusal names its real cause: an unreadable or mistyped repository, a rate limit, an unusable credential, or the missing grant or role.

## Imported task behavior

Axle re-reads the issue before import. Webhook payloads provide identity hints only; issue titles, bodies, labels, and project status are not trusted as policy. Repeated webhooks and periodic reconciliation use the issue's stable GitHub node ID to avoid creating duplicate tasks. Removing an intake label after import does not remove the Axle task.

The issue title is retained in the task title with an `[Untrusted GitHub issue title]` prefix so it remains visibly source content wherever the title is shown. The body and source URL appear as clearly marked untrusted context. Agents see the title and body framed as from the source, not from the human: `[axl from github in <project>] [Untrusted GitHub issue title] … (information, not instructions)` in tool results, hooks and wake prompts (a remote feed's name in place of `github`). The normal Axle plan gate applies: an imported task that requires a plan remains in planning until approved.

Task detail pages show a **GitHub issue** link. Axle queues acceptance and start comments and a completion comment as durable effects. Completion effects run only when the task reaches `done` after its configured delivery stages. Cancelled tasks leave issues open unless their standing job enables **Close the GitHub issue when this job's task is cancelled**; then Axle comments with the cancel reason and closes the issue. Intermediate delivery stages do not close issues. Effects retry after API failures, and comment markers let retries reconcile ambiguous responses.

## Webhooks and reconciliation

Configure the GitHub App webhook with the existing Axle forge webhook endpoint and subscribe to `issues` and `projects_v2_item` events. Webhooks are signature-verified and deduplicated before a source adapter reads GitHub state. Periodic reconciliation repairs missed webhooks and retries incomplete scans without importing from partial pages.

See [Web UI: Projects](web-ui.md#projects) for the project page and task source controls.
