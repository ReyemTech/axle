# Process roles: plan

Design: `docs/superpowers/specs/2026-12-17-process-roles-design.md`.

## Branch 1: `feat/axl-03b9f8d0-process-roles`

1. `src/config.rs`: `ServerRole::Web` (was `Api`), `parse` accepts `web` and `api`,
   `name()`, `Display`, `serves_web()`, `runs_background()`; `Overrides::role` wins over
   `AXL_ROLE`; new error text. Unit test: precedence, alias, error text.
2. `src/main.rs`: `axl serve --role ROLE`; log `axl: role: <name>` at start.
3. `src/http/mod.rs`: `/readyz` JSON on `Accept: application/json` (`readiness_json`):
   status, role, version, leader. Test in `tests/leader_lease.rs`: plain body unchanged, JSON
   per role.
4. `src/client/api.rs`: `Api::readiness()` and `Readiness`. `src/cli/status.rs`: `Role` row.
   Unit test on the row.
5. `src/embed/job.rs`, `src/embed/server.rs`: `Placement::Workers`, `JobSpec::on_workers()`,
   skipped on `web`. Test in `tests/server_builder/jobs.rs`.
6. Helm: `worker`, `autoscaling` values and schema; `axle.validateWorker`, worker labels;
   `AXL_ROLE=web` and HPA-aware replicas/PDB on the main Deployment;
   `templates/worker-deployment.yaml` (Deployment, PDB, metrics Service, ServiceMonitor);
   `templates/hpa.yaml`. `tests/helm.sh`: unchanged render when off, both Deployments, labels,
   PDBs, HPA, refusals.
7. Docs: `configuration.md` (role row), `cli.md` (`--role`, status row), `architecture.md`
   (Process roles), `deploy/kubernetes.md` and the chart README (a separate worker).
8. `just lint`; run `config`, `status`, `leader_lease`, `server_builder`, `http_version`,
   `http_v1`; `tests/helm.sh` when helm and yq are installed.

## Branch 2: `feat/axl-03b9f8d0-role-supervisor` (from branch 1's tip)

1. `src/supervise/`: `Supervisor` with a child spec (name, args, env), spawn with piped
   stdin/stdout/stderr, line prefixing, restart with backoff (1 s doubling to 30 s, reset
   after 60 s up), give up after 5 failures in 5 minutes, SIGTERM forwarding and a 12 s
   grace before SIGKILL, clean exit on a child's status 0. The policy (backoff, window) is a
   value, so tests run it with short times and `fake_bin` children.
2. `src/main.rs` `serve`: role `all` without `AXL_SUPERVISE=off`, on Unix, with a file or
   Postgres database: validate the config and prices, bind the startup listener, migrate,
   release it, compute the worker bind, run the supervisor. A supervised child
   (`AXL_SUPERVISED=1`) stops on stdin EOF.
3. Config: `AXL_WORKER_BIND`, `AXL_WORKER_METRICS_BIND`, `AXL_SUPERVISE`.
4. Events: 250 ms relay poll when the store has no `LISTEN` (SQLite).
5. SQLite cluster locks over lock files in `<db>.locks/`; store test.
6. `/readyz` JSON on a supervised web child includes the worker's readiness; `/metrics` merges
   the worker's series with a `role` label. `axl status`: `Worker` row.
7. Tests: supervisor restart, backoff, give-up, signal forwarding, prefixes (fake children);
   end to end: `axl serve` on SQLite in a temp dir spawns both, a wake event the worker
   publishes reaches the web child's `/v1/events` (or the UI SSE); existing tests that spawn
   `axl serve` keep working (the one that waits for `axl: listening on` accepts the `[web]`
   prefix); a test that needs one process sets `AXL_SUPERVISE=off`.
8. Docs: `configuration.md`, `architecture.md`, `cli.md` (`serve`, `status`, `service`).
9. `just lint` and the affected test binaries.
