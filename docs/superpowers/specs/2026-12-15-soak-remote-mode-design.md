# Soak remote mode and cluster soak: design

Axle task `axl-cfbecce9` (Scaling 2/3: a cluster soak on CAC-1 against a staging Axle). The
owner approved plan A (a throwaway CNPG Postgres) on 2026-12-07. This extends the
[load and soak harness](2026-12-07-soak-harness-design.md), whose local mode stays as it is.

## Goal

Measure what one Axle server carries on the hardware it runs on in the cluster, rather than on
a workstation, without touching production: same harness, same targets, numbers recorded in
`docs/`.

## The staging Axle

- A separate release in its own namespace, `axle-soak`, never the production release.
- A throwaway single-instance CloudNativePG cluster as its database, created for the soak and
  deleted with it. No production data is copied in.
- ClusterIP services only: no Ingress, no public host. The harness reaches it at
  `http://axle.axle-soak.svc:7420` and its metrics at `http://axle-metrics.axle-soak.svc:9420`.
- No GitHub token or GitHub App: the delivery engine has nothing to act on.
- Explicit CPU and memory requests and limits on the Axle pod, so the numbers name a size.
- The per-token rate limit raised (`AXL_RATE_LIMIT_PER_SEC`, `AXL_RATE_LIMIT_BURST`), since
  one token stands in for every simulated machine.
- The owner settings the load needs (`work.wake_on_new_task = true`, `work.autonomy = pickup`,
  `work.autonomy_idle_minutes = 5`) set before the run; agent tokens cannot write settings.

## Harness remote mode

- `--target-url URL` drives that server instead of starting one. It starts no server and
  creates no database. Each step registers new projects and sessions under names unique to
  the run and step (`github.com/axl-soak/r<run>-s<step>-team-<n>`, hosts
  `soak-r<run>-s<step>-<n>`), so steps do not share state in the one database.
- **The guard.** The production host `axle.cac-1.reyem.tech` is always refused, whatever the
  flags. Any other host must be loopback, an in-cluster service (`*.svc`,
  `*.svc.cluster.local`) or one named with `--staging-host`. Every non-loopback target also
  needs `--staging`, which confirms it is staging. The guard covers `--target-url`,
  `--metrics-url` and `--pg-stat-url`, and has unit tests.
- **The token** comes only from `AXL_SOAK_TOKEN` (a Secret in the cluster). It is checked
  once against `GET /v1/settings` and never printed, logged or written to the output.
- **Server resources without Prometheus.** The server gains two process gauges on its metrics
  listener (`AXL_METRICS_BIND`): `axl_process_resident_memory_bytes` and
  `axl_process_open_fds`. With `--metrics-url` the harness samples them every 5 s and keeps
  its per-method store profile, as locally. A window long enough to judge memory growth fails
  when the readings do not cover it.
- **Postgres connections.** `--pg-stat-url` (or `AXL_SOAK_PG_STAT_URL`, for a URL with a
  password) counts the target database's connections in `pg_stat_activity`.
- **Machine info.** `summary.json` records the target URL, the server version
  (`axl_build_info`), the harness pod's cgroup limits, and `NODE_TYPE` and `NODE_NAME`. The
  summary is also printed on stdout, so the Job's log holds it.

## Image and Job

- `Dockerfile.soak` builds a linux/arm64 image with only the harness. It is built and pushed
  to `ghcr.io/reyemtech/axle-soak:<sha>` only by a manual `workflow_dispatch` workflow,
  never by a release or on push.
- `deploy/soak/job.yaml`: a namespace-local Job in `axle-soak` with the token from Secret
  `axle-soak-token` (key `token`), required pod anti-affinity away from the Axle pod, its own
  requests and limits, nonroot with a read-only root filesystem and an `emptyDir` for output.

## The run

1. A ladder of 10, 50, 100 and 250 agents, 5 minutes each.
2. A 1-hour soak at the highest step that met the target (p95 under 200 ms, no errors or
   timeouts, wake lag p95 under 2 s, no lost frames, RSS growth under 5%).

**Stop rules**, checked throughout, end the run at once:

- node memory on the Axle node or the Job's node above 90%;
- production Axle's p95 latency moving (its `axl_http_request_seconds`) while the soak runs.

## Results and teardown

- The numbers go into `docs/` (Supported scale in `docs/configuration.md`), naming the node
  type and the Axle pod's limits.
- Teardown: delete the Job, the Secret, the staging release, the CNPG cluster and its volumes,
  and the `axle-soak` namespace. Nothing is left running.

## Not in scope

Changes to production, autoscaling, more than one replica, and a public staging host.
