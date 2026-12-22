# Run on Kubernetes

[![Artifact Hub](https://img.shields.io/endpoint?url=https://artifacthub.io/badge/repository/axle)](https://artifacthub.io/packages/search?repo=axle)

The Helm chart is published as an OCI artifact next to the image and listed on
[Artifact Hub](https://artifacthub.io/packages/search?repo=axle). It runs Axle with SQLite on
a PVC (one replica) or an external Postgres (one or more replicas). Every value is documented in the
[chart README](../../deploy/helm/axle/README.md), [values.yaml](../../deploy/helm/axle/values.yaml)
and [values.schema.json](../../deploy/helm/axle/values.schema.json).

[Supported scale](../configuration.md#supported-scale) has the measured agent counts per
database and what to tune; to scale out, see [several replicas](#several-replicas).

## Install

```sh
helm install axle oci://ghcr.io/reyemtech/charts/axle \
  --namespace axle --create-namespace
```

For reproducible installs, pin a chart release with `--version <release>`.

With the defaults you get SQLite on a 1 Gi PVC and secret sign-in with a generated secret,
kept across upgrades. The install notes print the command that reads it.

Machines connect from **Tokens → Connect a machine** in the web UI (set `publicUrl` first;
see below). To create a token by hand instead, run this inside the pod (it is shown once;
keep it out of prompts and chat):

```sh
kubectl exec -n axle deploy/axle -- axl token create --label laptop
```

`deploy/axle` assumes the release name `axle`; the install notes print the exact name.

### Verify the chart signature

Each released chart is signed keyless with [cosign](https://docs.sigstore.dev/cosign/) by the
release workflow (no key to download: the signature's certificate names the workflow, and
the signature is recorded in Sigstore's public Rekor log). Check it before you install, with
cosign v3 or later (the release signs in the Sigstore bundle format cosign v3 uses):

```sh
cosign verify ghcr.io/reyemtech/charts/axle:X.Y.Z \
  --certificate-identity-regexp '^https://github\.com/ReyemTech/axle/\.github/workflows/docker\.yml@' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

Charts published before this signing was added (0.1.13 and earlier) carry no signature.

## Install with Argo CD

[`deploy/argocd/application.yaml`](../../deploy/argocd/application.yaml) is an Argo CD
Application for the same OCI chart. Argo CD renders with `helm template`, which cannot keep
a generated sign-in secret, so create it first ([why](#secret-with-your-own-secret-gitops-pulumi-argo-cd)):

```sh
kubectl create namespace axle
kubectl create secret generic axle-admin -n axle \
  --from-literal=admin-secret="$(openssl rand -hex 16)"
```

Set `publicUrl` in the file to the address machines reach Axle at (or set it to `""` and
add an ingress host, which it is then derived from), then apply it:

```sh
kubectl apply -n argocd -f deploy/argocd/application.yaml
```

`targetRevision: "*"` follows the latest release, and the automated sync policy upgrades
as soon as a new chart is published. To upgrade on your own terms, pin a version, for
example `targetRevision: 0.3.3`. Other values go under `spec.source.helm.valuesObject`.

## Values summary

| Value | Default | Meaning |
|---|---|---|
| `replicaCount` | `1` | More than 1 needs `database.mode: postgres` ([several replicas](#several-replicas)); the chart refuses it with SQLite. |
| `worker.enabled` | `false` | Postgres only: run the background work in its own Deployment, `<fullname>-worker` (`AXL_ROLE=worker`), and the API, MCP and UI in `<fullname>` (`AXL_ROLE=web`). See [a separate worker](#a-separate-worker). |
| `worker.replicaCount` / `.resources` / `.probes` | `1` / `{}` / `{}` | The worker Deployment's replicas (a PDB above 1), resources (empty: `resources`) and probe timings (an empty entry takes `probes`). |
| `autoscaling.enabled` / `.minReplicas` / `.maxReplicas` / `.targetCPUUtilizationPercentage` | `false` / `2` / `5` / `70` | A CPU HorizontalPodAutoscaler for the web Deployment only; needs `worker.enabled` and `resources.requests.cpu` (the target is a share of it). |
| `image.repository` / `image.tag` | `ghcr.io/reyemtech/axle` / chart appVersion | The image. |
| `database.mode` | `sqlite` | `sqlite` (PVC at `/data`, `Recreate` rollouts) or `postgres`. |
| `database.existingSecret` / `database.urlKey` | `""` / `DATABASE_URL` | Postgres only: the Secret and key holding the connection URL. |
| `persistence.size` / `persistence.storageClass` | `1Gi` / cluster default | SQLite only. |
| `ui.auth.mode` | `secret` | `secret`, `none` or `trustedHeader`. |
| `ui.auth.secret.existingSecret` / `.key` / `.value` | `""` / `admin-secret` / `""` | Secret mode. Empty value: generated once. |
| `ui.auth.trustedHeader.name` | `""` | Trusted-header mode: the header your proxy sets. |
| `ui.allowedHosts` | `[]` | Extra `Host` names. Ingress hosts and service names are added automatically. |
| `ui.cookieSecure` | `null` | `null` means on when the ingress has TLS. |
| `publicUrl` | `""` | The address clients use (`AXL_PUBLIC_URL`), served in `/install.sh` and by **Connect a machine**. Empty: derived from the first ingress host (`https` when `ingress.tls` is set, else `http`). With no ingress host it stays unset and a non-loopback server answers 503. |
| `trustedProxyHeader` | `null` | Header the enrollment rate limit reads the client address from (`AXL_TRUSTED_PROXY_HEADER`). `null` means `X-Forwarded-For` when `ingress.enabled` is true and unset otherwise; `""` never sets it. Use it only when your ingress overwrites the header. |
| `service.type` / `service.port` | `ClusterIP` / `7420` | The service. |
| `ingress.*` | disabled | Class, annotations, hosts, TLS. Always routes to the `http` port only. |
| `metrics.enabled` / `metrics.port` | `false` / `9420` | The Prometheus listener (`AXL_METRICS_BIND=0.0.0.0:<port>`), a `metrics` container port and a separate `<fullname>-metrics` Service, always `ClusterIP`. See [Metrics](#metrics). |
| `metrics.serviceMonitor.enabled` / `.interval` / `.scrapeTimeout` / `.labels` | `false` / `30s` / `""` / `{}` | A prometheus-operator ServiceMonitor for the metrics Service. Needs `metrics.enabled`. |
| `github.tokenSecret.name` / `.key` | `""` / `token` | An existing Secret holding a read-only GitHub token, mounted as `AXL_GITHUB_TOKEN` for the [GitHub delivery source](../delivery.md#github). Empty name: the source is off. |
| `github.mergeTokenSecret.name` / `.key` | `""` / `token` | An existing Secret holding a second fine-grained GitHub token with **Contents** and **Pull requests** read and write ([permissions](../delivery.md#the-merge-token)), mounted as `AXL_GITHUB_MERGE_TOKEN` for every write: [merging from the task page](../delivery.md#merging-from-the-task-page), review-round requests and retargeting stacked PRs. Needs `github.tokenSecret` too. Empty name: nothing merges from the UI. In the read token's Secret, give it its own key. |
| `secretKeySecret.name` / `.key` | `""` / `secret-key` | An existing Secret holding 32 random bytes in standard base64 (`openssl rand -base64 32`), mounted as `AXL_SECRET_KEY` to seal [delivery webhook](../delivery.md#signed-webhook) secrets. Empty name: webhooks are off. Keep the same key across upgrades. |
| `extraEnv` | `[]` | Other server settings, such as `AXL_RATE_LIMIT_PER_SEC`. |
| `resources`, `nodeSelector`, `tolerations`, `affinity`, `podAnnotations` | empty | Scheduling. |
| `migrations.initContainer.enabled` | `true` | Postgres only: an init container `migrate` runs `axl migrate` before the server starts. See [Probes and long migrations](#probes-and-long-migrations). |
| `probes.startup.periodSeconds` / `.failureThreshold` | `10` / `60` | The startup probe (`/healthz`): how long a start may take, here 10 min, before Kubernetes restarts the container. See [Probes and long migrations](#probes-and-long-migrations). |
| `probes.liveness.periodSeconds` / `.failureThreshold` | `10` / `3` | The liveness probe (`/healthz`), once the startup probe has passed. |
| `probes.readiness.periodSeconds` / `.failureThreshold` | `5` / `3` | The readiness probe (`/readyz`): the database answers. |
| `terminationGracePeriodSeconds` | `15` | The server drains for up to 5 s on SIGTERM. |

The pod runs as non-root with a read-only root filesystem and all capabilities dropped, and
has startup and liveness (`/healthz`) and readiness (`/readyz`) probes.

## Probes and long migrations

Every start runs the pending database migrations before the server is ready, and an upgrade
that backfills a large table can take minutes. A migration runs in one transaction, so a
container killed halfway rolls it back, and the next start runs it again from the beginning.
With only a liveness probe, a migration longer than the probe's patience (30 s at 10 s x 3)
never finishes: the container restarts in a loop.

Three things prevent that:

- **Postgres: an init container migrates first.** With `database.mode: postgres` the pod
  has an init container named `migrate` (on by default, `migrations.initContainer.enabled`)
  that runs `axl migrate` with the server's image, database Secret (and
  `database.migrateUrlKey`, when set), `extraEnv` and security context. Kubernetes never probes init
  containers, so a migration of any length runs to the end; the server container starts
  after it and finds nothing pending. Follow it with:

  ```sh
  kubectl logs -n axle <pod> -c migrate -f
  ```

  SQLite has no init container: its migrations are quick and run in the server container,
  on the pod's PVC.

- **One migrator at a time, without a queue.** A migrator (the init container, `axl migrate`
  or a starting server) tries the database's migration lock and, while another holds it,
  logs `axl: waiting for another migrator: the migration lock is held by backend <pid>…`
  and tries again with backoff (up to every 10 s), instead of waiting inside Postgres. Its
  session also sets `client_connection_check_interval`, so the session of a migrator that
  was killed ends within seconds and gives the lock back: restarts no longer pile up
  sessions waiting on the lock. With `database.migrateUrlKey` the runtime role's grants run
  under the same lock, after the migrations, so pods starting together never collide.

- **The server answers while it migrates.** `axl serve` opens its port before it opens the
  database. Until the database is migrated and the server is up, `/healthz` answers 200 and
  `/readyz` and every other request answer 503 `starting`, so the pod stays out of the
  Service but is not killed. The log shows the progress:

  ```text
  axl: starting on http://0.0.0.0:7420 (/healthz ok, /readyz 503 until the database is ready)
  axl: migrating the database: 1 pending, 77 already applied
  axl: migration 202612132230 delivery_merges…
  axl: migration 202612132230 delivery_merges done in 42.17s
  axl: migrations done in 42.2s (1 applied)
  ```

- **A startup probe.** Kubernetes runs the liveness and readiness probes only after the
  startup probe has passed once. The chart's startup probe asks `/healthz` every 10 s and
  allows 60 failures (10 min), which covers a start that is slow before the port opens (an
  unreachable database, an image older than this behaviour). Raise it for a very large
  database:

  ```yaml
  probes:
    startup:
      periodSeconds: 10
      failureThreshold: 180   # 30 min
  ```

If a pod restarts during an upgrade, its last log lines name the migration it was in.

## Database

```yaml
# SQLite (default)
database:
  mode: sqlite
persistence:
  size: 1Gi
  # storageClass: fast-ssd
```

```yaml
# Postgres: the URL comes from an existing Secret; no PVC
database:
  mode: postgres
  existingSecret: axle-db
  urlKey: DATABASE_URL
```

```sh
kubectl create secret generic axle-db -n axle \
  --from-literal=DATABASE_URL='postgres://axle:password@db.example.com:5432/axle'
```

### Moving an existing server here

To bring the data of a server you already run (say, the local SQLite one from `axl install`)
into this deployment, start it with an empty database, then run on the old server's machine:

```sh
axl move --from local --to https://axle.example.com
```

It checks both run the same version, copies every record in one transaction, verifies the
counts and offers to point the machine at the new server. The old server is left untouched
as a rollback. See [moving to another server](../cli.md#moving-to-another-server).

### Backups

The image has no shell or `sqlite3`, so back up SQLite with a VolumeSnapshot or from a helper
pod that mounts the `<release>-data` PVC, and Postgres with `pg_dump` as a superuser. See
[back up and restore](backup.md#kubernetes).

## UI sign-in, one example per mode

### `secret` with your own Secret (GitOps, Pulumi, Argo CD)

`helm template` cannot look up a Secret the chart generated, so a GitOps render would get a
new secret every time. Create it yourself:

```sh
kubectl create secret generic axle-admin -n axle \
  --from-literal=admin-secret="$(openssl rand -hex 16)"
```

```yaml
ui:
  auth:
    mode: secret
    secret:
      existingSecret: axle-admin
      key: admin-secret
```

### `none` (reachable only over a VPN or tailnet)

Anyone who reaches the UI acts as the human, and the install notes print a warning. Only
allowlisted `Host` names are served.

```yaml
ui:
  auth:
    mode: none
  allowedHosts:
    - axle.tailnet-example.ts.net
```

### `trustedHeader` (behind oauth2-proxy)

The proxy must set the header and strip it from client requests. Route all UI traffic
through it and block direct access to the pod, for example with a NetworkPolicy.

```yaml
ingress:
  enabled: true
  className: nginx
  annotations:
    nginx.ingress.kubernetes.io/auth-url: "https://$host/oauth2/auth"
    nginx.ingress.kubernetes.io/auth-signin: "https://$host/oauth2/start?rd=$escaped_request_uri"
    nginx.ingress.kubernetes.io/auth-response-headers: X-Auth-Request-Email
    nginx.ingress.kubernetes.io/proxy-buffering: "off"
    nginx.ingress.kubernetes.io/proxy-read-timeout: "3600"
  hosts:
    - host: axle.example.com
  tls:
    - secretName: axle-tls
      hosts: [axle.example.com]
ui:
  auth:
    mode: trustedHeader
    trustedHeader:
      name: X-Auth-Request-Email
```

Agents are not affected by any of this: `/mcp` and `/v1` always need a bearer token.

## Several replicas

With `database.mode: postgres`, set `replicaCount` above 1:

```yaml
replicaCount: 3
database:
  mode: postgres
  existingSecret: axle-db
```

The chart then adds a PodDisruptionBudget (`minAvailable: 1`) and spreads the pods across
nodes (soft: `ScheduleAnyway`). Postgres rolls out with `maxSurge: 1` and
`maxUnavailable: 0` at any replica count: a new pod migrates and turns ready before an old
one stops. Requirements:

- **A direct connection.** `DATABASE_URL` must reach Postgres directly or through a
  session-mode pooler, **not pgbouncer in transaction mode**: the leader lease's advisory
  lock, the event relay's `LISTEN/NOTIFY` and the migration lock need session-level
  connections.
- **Connections per replica:** `AXL_DB_POOL_SIZE` plus the leader connection, the relay's
  listener and up to 6 cluster-lock connections; size `max_connections` for all replicas.
- **Synchronised node clocks** (NTP), for the leader heartbeat.
- **Rollback** (`helm rollback`) works across additive migrations when the release you roll
  back to is newer than v0.2.6 ([releasing](../releasing.md#schema-changes-across-releases)).

Per-token API rate limits stay per replica, so with N replicas a token may make up to N
times `AXL_RATE_LIMIT_PER_SEC` ([architecture](../architecture.md#running-more-than-one-replica)).
SQLite stays one replica with `Recreate` rollouts; the chart refuses `replicaCount` above 1.

## A separate worker

With Postgres, `worker.enabled: true` splits the server by [process
role](../architecture.md#process-roles):

```yaml
replicaCount: 2          # web pods
database:
  mode: postgres
  existingSecret: axle-db
worker:
  enabled: true
  replicaCount: 2        # one leads, one stands by
autoscaling:             # optional, web pods only
  enabled: true
  minReplicas: 2
  maxReplicas: 6
resources:
  requests:
    cpu: 250m            # the autoscaler's target is a share of this; required with it
```

- `<fullname>` runs `AXL_ROLE=web`: the API, MCP, the UI and the event streams, behind the
  Service and the ingress. `replicaCount` (or the autoscaler) and its PDB apply to it, and
  only it runs the `migrate` init container.
- `<fullname>-worker` runs `axl serve --role worker`: the tickers, the autonomy publisher
  and the delivery engine, behind the leader lease, so one worker pod works at a time and
  another takes over within about 30 s. It has no Service; its probes hit port 7420 in the
  pod, and with `metrics.enabled` its `/metrics` has its own ClusterIP Service,
  `<fullname>-worker-metrics` (and a second ServiceMonitor). `worker.replicaCount`,
  `worker.resources` and `worker.probes` are its own; above one replica it gets a PDB.
- With `worker.enabled: false` (the default) the chart renders what it always did: one
  Deployment whose pods run every role. Each pod's `axl serve` is then the supervisor, with a
  web and a worker process in the one container (the worker on a free loopback port); with
  `metrics.enabled` the pod's `/metrics` carries both, labelled `role`. Add
  `AXL_SUPERVISE=off` to `extraEnv` for one process per pod.

The chart refuses `worker.enabled` with SQLite (schema and template), `autoscaling` without
the worker or without `resources.requests.cpu`, and an `extraEnv` entry named `AXL_ROLE` beside the worker. The chart's
`axl_*` alerts select the web metrics Service's job; point `metrics.prometheusRule.selector`
at both jobs to cover the worker.

## Ingress

Axle streams events over SSE (`/v1/events`, `/ui/live`), so the ingress must not buffer
responses and must keep idle connections open. With `className` empty or an nginx class,
the chart sets these ingress-nginx annotations itself; set a key in `ingress.annotations`
to override it, or the equivalent for another controller:

```yaml
ingress:
  enabled: true
  className: nginx
  # set by the chart: proxy-buffering "off", proxy-read-timeout and proxy-send-timeout "3600"
  hosts:
    - host: axle.example.com
  tls:
    - secretName: axle-tls
      hosts: [axle.example.com]
```

With `ingress.tls` set, `ui.cookieSecure` turns on automatically. Harnesses then use
`AXL_SERVER_URL=https://axle.example.com`.

## Metrics

`metrics.enabled` turns on the server's Prometheus listener: the chart sets
`AXL_METRICS_BIND=0.0.0.0:<metrics.port>`, adds a `metrics` port to the pod, and creates a
separate `<release>-axle-metrics` Service (the base name cut to 55 characters), always `ClusterIP`. The listener answers only
`GET /metrics` and has **no sign-in**, so the main Service never carries the metrics port
(a `LoadBalancer` or `NodePort` `service.type` does not expose it) and the ingress always
routes to `http`; scrape it from inside the cluster.
The metric names and what they mean are in [Configuration: Metrics](../configuration.md#metrics),
and the exposure in [Security: metrics](../security.md#metrics).

```yaml
metrics:
  enabled: true
  port: 9420
  # With the prometheus-operator (e.g. kube-prometheus-stack) installed:
  serviceMonitor:
    enabled: true
    interval: 30s
    scrapeTimeout: 10s        # optional; empty uses Prometheus's default
    labels:
      release: kube-prometheus-stack   # whatever your Prometheus selects ServiceMonitors by
```

`serviceMonitor.enabled` without `metrics.enabled` fails the render, since there would be no
port to scrape. Without the operator, leave `serviceMonitor` off and point a scrape job at
the metrics Service (`<release>-axle-metrics.<namespace>.svc:9420`). To limit who can reach
the port, add a NetworkPolicy that admits only your Prometheus pods to it.

Example queries:

```promql
# Wakes failing, by trigger, over the last hour
sum by (trigger) (increase(axl_wakes_total{outcome="failed"}[1h]))
# Tasks autonomy is holding, by reason
sum by (reason) (axl_autonomy_held_tasks)
# GitHub budget left (the GitHub client's last reading)
axl_github_rate_limit_remaining
```

The chart ships Axle's operational alerts (slow routes, a saturated database pool, failing
background jobs, a failing event relay, Axle down) as a `PrometheusRule`; every threshold,
duration and severity is a value, and each alert links to its runbook. See
[Monitoring: Alert rules](../monitoring.md#alert-rules):

```yaml
metrics:
  enabled: true
  prometheusRule:
    enabled: true
    labels:
      release: kube-prometheus-stack   # whatever your Prometheus selects rules by
```

A Grafana dashboard is in `deploy/grafana/axle.json`
([Monitoring: Grafana dashboard](../monitoring.md#grafana-dashboard)).

More example alerts on the workflow series, which the chart does not ship, as a
prometheus-operator `PrometheusRule` of your own (the same `rules` work in a plain
Prometheus rules file):

```yaml
apiVersion: monitoring.coreos.com/v1
kind: PrometheusRule
metadata:
  name: axle
  labels:
    release: kube-prometheus-stack
spec:
  groups:
    - name: axle
      rules:
        - alert: AxleWakesFailing
          expr: sum by (trigger) (increase(axl_wakes_total{outcome="failed"}[30m])) > 0
          for: 15m
          annotations:
            summary: "Axle wakes for {{ $labels.trigger }} are failing"
        - alert: AxleTasksHeld
          expr: sum by (reason) (axl_autonomy_held_tasks) > 0
          for: 1h
          annotations:
            summary: "Autonomy has held tasks for an hour ({{ $labels.reason }})"
        - alert: AxleGitHubRateLimitLow
          expr: axl_github_rate_limit_remaining < 500
          for: 10m
          annotations:
            summary: "GitHub has {{ $value }} requests left this hour"
        - alert: AxleNoBridges
          expr: axl_sse_subscribers{stream="v1"} == 0
          for: 30m
          annotations:
            summary: "No agent bridge is connected to Axle"
        - alert: AxleScrapeErrors
          expr: increase(axl_scrape_errors_total[15m]) > 0
          annotations:
            summary: "Axle could not read the database for its gauges"
```

`AxleScrapeErrors` means the leader could not read the database for its gauges; the chart's
`AxleDbPoolSaturated` and `AxleSlowRoute` cover database latency.

## Check the chart

```sh
bash tests/helm.sh
```

It lints and renders every mode and asserts the variables, the Secret, the schema
rejections, the merged allowed hosts, and the metrics Service, ServiceMonitor,
PrometheusRule and ingress backend.
