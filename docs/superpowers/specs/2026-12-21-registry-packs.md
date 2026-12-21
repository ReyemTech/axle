# Project registry packs

The Registry tab lets the owner inspect third-party data at the exact revision Axle read.
A project approval pins the entry and any file it names. Reading a registry has no effects
on a project's settings, prices or tasks. The four pack kinds need no network permissions.
Skills sources supersede instruction packs.

* Settings list project overrides in `set`. Check the whole bundle against the settings
  catalog, workspace locks and job references. Display current and proposed values. Bind
  apply to that review and require explicit confirmation of gated changes.
* A tier preset adds a validated custom preset to the approving project's effective
  presets. The underlying owner catalog is shared, so changing it would affect unrelated
  projects. Preserve its lock, name checks and limit of 50. Require gated review.
* Price files overlay the server table for the approving project. Both ingest and explicit
  repricing use the record's project. Reading or approving never rewrites history.
* Check rules create a proposal through the task import path. The external identity binds
  project, registry and checksum. Quote the file as untrusted data and require a PR for a
  human to merge. Reject a framed body beyond the task limit.

Reuse registry snapshots, project approvals, the audit log and external references. No new
schema is required. UI and owner API actions must enforce the same reviews.
