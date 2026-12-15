# Soak remote mode and cluster soak Implementation Plan

> **For agentic workers:** implement this plan in the task worktree and follow the approved Axle plan.

**Goal:** Run the load and soak harness inside the cluster against a throwaway staging Axle,
and record the measured numbers, without touching production.

**Architecture:** The existing `examples/soak.rs` gains a remote mode (`--target-url`) under a
host guard. The server gains process gauges on its metrics listener. An arm64 image runs the
harness as a Job next to a staging Axle with its own CNPG Postgres.

**Spec:** [`docs/superpowers/specs/2026-12-15-soak-remote-mode-design.md`](../specs/2026-12-15-soak-remote-mode-design.md).
Approved by the owner on 2026-12-07: plan A, a throwaway CNPG.

## Step 1: harness remote mode (repo only)

- [ ] `--target-url`, with the token from `AXL_SOAK_TOKEN`, never printed; no server start and
  no database creation; project and host names unique per run and step.
- [ ] The guard: always refuse `axle.cac-1.reyem.tech`; accept only loopback, `*.svc`,
  `*.svc.cluster.local` or `--staging-host`; require `--staging` for any non-loopback target.
  Unit tests.
- [ ] `--metrics-url`: `axl_process_resident_memory_bytes` and `axl_process_open_fds` added to
  `src/metrics.rs`, sampled every 5 s. `--pg-stat-url`: `pg_stat_activity` connections.
- [ ] Machine info: cgroup limits, `NODE_TYPE`, `NODE_NAME`; the summary on stdout.
- [ ] `Dockerfile.soak` (arm64) and a manual `workflow_dispatch` workflow pushing
  `ghcr.io/reyemtech/axle-soak:<sha>`; nothing builds it automatically.
- [ ] `deploy/soak/job.yaml`: namespace `axle-soak`, Secret `axle-soak-token`, anti-affinity
  away from the Axle pod, resources set.
- [ ] Docs: remote mode, the guard and the cluster run in `CONTRIBUTING.md`; the new gauges in
  `docs/configuration.md`.
- [ ] Verify: `cargo test --example soak`, the metrics tests, a local smoke run, a remote
  smoke run against a loopback server, `cargo fmt --check`, `cargo clippy`.

## Step 2: staging environment (cluster)

- [ ] Namespace `axle-soak`; a single-instance CNPG cluster for it.
- [ ] Axle released as `axle` there: ClusterIP only, no GitHub token, explicit requests and
  limits, metrics listener on, rate limits raised, the three `work.*` settings set.
- [ ] A token in Secret `axle-soak-token`; the image built by the manual workflow.

## Step 3: the run

- [ ] Ladder 10, 50, 100, 250 at 5 minutes each, then a 1-hour soak at the highest passing step.
- [ ] Stop at once if node memory passes 90% or production's p95 moves.
- [ ] Keep the Job log (the summary) and `summary.json`.

## Step 4: results and teardown

- [ ] Write the numbers into Supported scale in `docs/configuration.md`, with the node type and
  the pod's limits.
- [ ] Delete the Job, the Secret, the staging release, the CNPG cluster and its volumes, and
  the namespace.
