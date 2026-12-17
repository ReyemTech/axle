# GitHub Issue task sources

Project Sources turn matching GitHub Issues into Axle tasks. Open a project in **Projects** and configure its **Task sources** section. Sources are disabled until the repository and intake rule have been saved and validated.

## Configure intake

Choose a repository and one trigger:

- **Issue label** imports open issues while the configured label is present. The default label is `axle`.
- **Projects v2 status** imports open issues currently in the configured project and status field value, commonly `Todo`.

The GitHub credential needs Issues read access to validate and import Issues, and Issues write access to post lifecycle comments and close completed Issues. Projects v2 intake also needs access to the selected project and status field. Axle checks read access when enabling the source; that probe does not prove write access. A missing write permission appears as a retrying lifecycle effect when GitHub refuses the write.

## Imported task behavior

Axle re-reads the issue before import. Webhook payloads provide identity hints only; issue titles, bodies, labels, and project status are not trusted as policy. Repeated webhooks and periodic reconciliation use the issue's stable GitHub node ID to avoid creating duplicate tasks. Removing an intake label after import does not remove the Axle task.

The issue title is retained in the task title with an `[Untrusted GitHub issue title]` prefix so it remains visibly source content wherever the title is shown. The body and source URL appear as clearly marked untrusted context. The normal Axle plan gate applies: an imported task that requires a plan remains in planning until approved.

Task detail pages show a **GitHub issue** link. Axle queues acceptance and start comments and a completion comment as durable effects. Completion effects run only when the task reaches `done` after its configured delivery stages; cancelled tasks and intermediate delivery stages do not close the issue. Effects retry after API failures, and comment markers let retries reconcile ambiguous responses.

## Webhooks and reconciliation

Configure the GitHub App webhook with the existing Axle forge webhook endpoint and subscribe to `issues` and `projects_v2_item` events. Webhooks are signature-verified and deduplicated before a source adapter reads GitHub state. Periodic reconciliation repairs missed webhooks and retries incomplete scans without importing from partial pages.

See [Web UI: Projects](web-ui.md#projects) for the project page and task source controls.
