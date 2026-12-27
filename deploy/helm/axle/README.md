# Axle Helm chart

[![Artifact Hub](https://img.shields.io/endpoint?url=https://artifacthub.io/badge/repository/axle)](https://artifacthub.io/packages/search?repo=axle)

Installs the Axle coordination server with SQLite on a PVC (one replica) or an external
Postgres (one or more replicas). The [Kubernetes guide](../../../docs/deploy/kubernetes.md) covers install,
database modes and ingress, and [installing with Argo CD](../../../docs/deploy/kubernetes.md#install-with-argo-cd);
this page covers the `ui` block. Every value is commented in
[values.yaml](values.yaml) and checked by [values.schema.json](values.schema.json).

## Connecting machines (`publicUrl`)

`publicUrl` sets `AXL_PUBLIC_URL`, the address **Tokens → Connect a machine**, `/install.sh`
and enrollment hand to clients. Leave it empty to derive it from the first ingress host
(`https` when `ingress.tls` is set, else `http`); set it explicitly when the public address
differs from the ingress, for example `publicUrl: https://axle.example.com`. With neither,
the variable is unset and a server bound beyond loopback answers 503 on those endpoints.

`trustedProxyHeader` sets `AXL_TRUSTED_PROXY_HEADER`, the header the enrollment rate limit
reads the client address from. Without it every client behind an ingress shares one limit of
10 requests a minute. When `ingress.enabled` is true and the value is unset (`null`), the chart
sets `X-Forwarded-For`; set another header (`trustedProxyHeader: X-Real-IP`) or `""` to send
none. The header is trusted as sent, so use it only when your ingress overwrites it; see
[security](../../../docs/security.md#enrollment).

`github.webhookUrl` sets `AXL_GITHUB_WEBHOOK_URL`, the address GitHub delivers webhooks to,
when it differs from `publicUrl`: a private UI behind a public hooks host, for example
`github.webhookUrl: https://hooks.example.com/v1/forge/github/webhook`. Empty, the server
expects `publicUrl` plus `/v1/forge/github/webhook`. Engine Health, `axl status` and
`axl github app sync` use it as the expected webhook URL.

An `extraEnv` entry named `AXL_PUBLIC_URL`, `AXL_TRUSTED_PROXY_HEADER` or `AXL_GITHUB_WEBHOOK_URL` overrides the chart's own value (no duplicate env entry is rendered).

## Process roles (`worker`, `autoscaling`)

| Value | Default | Meaning |
|---|---|---|
| `worker.enabled` | `false` | Postgres only: the background work runs in `<fullname>-worker` (`AXL_ROLE=worker`, no Service but its metrics one), the API, MCP and UI in `<fullname>` (`AXL_ROLE=web`). Off: one Deployment, as before. |
| `worker.replicaCount` / `.resources` / `.probes` | `1` / `{}` / `{}` | The worker's replicas (a PDB above 1), resources (empty: `resources`) and probe timings (an empty entry takes `probes`). |
| `autoscaling.enabled` / `.minReplicas` / `.maxReplicas` / `.targetCPUUtilizationPercentage` | `false` / `2` / `5` / `70` | A CPU HorizontalPodAutoscaler for the web Deployment only. Needs `worker.enabled` and `resources.requests.cpu`. |

See [a separate worker](../../../docs/deploy/kubernetes.md#a-separate-worker).

## Fleet node (`fleetNode`)

Off by default. On: `<fullname>-fleet-node`, one `axl node run` pod from the axle-runner image
that starts each run as a locked-down pod with kubectl (the `k8s` executor), its
ServiceAccount, a Role and RoleBinding in the runs namespace, and a NetworkPolicy for the run
pods. The node's `node.toml` must say `executor = "k8s"` and name the runs namespace in
`[k8s] namespace`.

| Value | Default | Meaning |
|---|---|---|
| `fleetNode.enabled` | `false` | Render the fleet node objects. |
| `fleetNode.existingSecret` | `""` | Required when enabled (the render fails without it): a Secret with the keys `node.toml` and `node-token`, the files `axl node enroll` writes. Mounted at `/home/axl/.axl/`. |
| `fleetNode.runsNamespace` | `""` | Where the run pods go, and the Role, RoleBinding and NetworkPolicy with them; empty is the release namespace. |
| `fleetNode.image.repository` / `.tag` / `.pullPolicy` | `ghcr.io/reyemtech/axle-runner` / `""` / `IfNotPresent` | The node's image; an empty tag is the chart `appVersion`. |
| `fleetNode.resources` | requests `50m` / `128Mi`, limit `512Mi` | The node daemon's container; each run pod's limits come from `[k8s]` in `node.toml`. |
| `fleetNode.networkPolicy.enabled` | `true` | A NetworkPolicy on every pod labelled `axl.run` in the runs namespace: no ingress; egress to kube-dns (UDP and TCP 53), the Axle server pods (TCP 7420) and TCP 443 anywhere but `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16` and `100.64.0.0/10`. |
| `fleetNode.networkPolicy.extraEgress` | `[]` | NetworkPolicy egress rules appended as they are, such as the ingress controller when `publicUrl` resolves to a private address. |

The node pod runs as uid 10001 with a read-only root filesystem, no capabilities and
`RuntimeDefault` seccomp, one replica with the `Recreate` strategy. See
[run a fleet node in Kubernetes](../../../docs/fleets.md#run-a-fleet-node-in-kubernetes).

## Threads and database pool (`server`, `database`)

Each value is unset (`null`) by default and renders its env var on the web and worker pods
only when set; an `extraEnv` entry of the same name wins.

| Value | Env | Meaning |
|---|---|---|
| `server.workerThreads` | `AXL_WORKER_THREADS` | Async runtime threads per process (default one per core the container sees). |
| `database.poolSize` | `AXL_DB_POOL_SIZE` | Most connections per pod (default 10). On Postgres keep replicas × (poolSize + about 10) under `max_connections`. |
| `database.minConnections` | `AXL_DB_MIN_CONNECTIONS` | Connections each pod keeps open (default 0), at most `poolSize`. |
| `database.idleTimeoutSeconds` | `AXL_DB_IDLE_TIMEOUT_SECS` | Seconds before an idle connection above the minimum closes (default 600). |

See [threads, pool and replicas](../../../docs/configuration.md#threads-pool-and-replicas).

## Migrations and probes (`migrations`, `probes`)

| Value | Default | Meaning |
|---|---|---|
| `migrations.initContainer.enabled` | `true` | Postgres only: an init container `migrate` runs `axl migrate` before the server (`kubectl logs <pod> -c migrate`). |
| `probes.startup.periodSeconds` / `.failureThreshold` | `10` / `60` | `GET /healthz` until it answers, for up to 10 min. Liveness and readiness start only after it passes. |
| `probes.liveness.periodSeconds` / `.failureThreshold` | `10` / `3` | `GET /healthz`: restarts the container after 3 failures. |
| `probes.readiness.periodSeconds` / `.failureThreshold` | `5` / `3` | `GET /readyz`: the database answers. |

Every start runs the pending database migrations, and one that backfills a large table can
take minutes. A container killed halfway rolls its migration back and starts it over, so a
liveness probe that gives up first restarts the pod forever. On Postgres the `migrate` init
container runs the migrations, and init containers are never probed. The server also answers
`/healthz` while it migrates (and `/readyz` 503), and the startup probe holds the liveness
probe off for 10 min besides; raise `probes.startup.failureThreshold` for a very large database. See
[probes and long migrations](../../../docs/deploy/kubernetes.md#probes-and-long-migrations).

## Knowledge embeddings (`embeddings`)

On by default: the chart runs [Text Embeddings Inference](https://github.com/huggingface/text-embeddings-inference)
(TEI, the CPU image, amd64 only) as `<fullname>-embeddings`, a Deployment and a ClusterIP
Service on port 8080 that answers an OpenAI-compatible `POST /v1/embeddings`. It runs as the
chart's non-root user with a read-only root filesystem, and its probes are `GET /health`.

| Value | Default | Meaning |
|---|---|---|
| `embeddings.enabled` | `true` | Off: no TEI objects, and knowledge search stays keyword only. |
| `embeddings.externalEndpoint` | `""` | An OpenAI-compatible endpoint you run elsewhere. Set: no TEI is deployed; Axle uses it without deploying TEI. |
| `embeddings.model` | `BAAI/bge-small-en-v1.5` | The model TEI downloads from the Hugging Face Hub: 33M parameters, 384-dim vectors, about 130 MB, fast on CPU. Change it together with the `knowledge.embeddings_model` setting, which is what re-embeds the notes and docs; changing only this value mixes vectors from two models. |
| `embeddings.image.repository` / `.tag` | `ghcr.io/huggingface/text-embeddings-inference` / `cpu-1.10.1` | The TEI image. |
| `embeddings.nodeSelector` | `kubernetes.io/arch: amd64` | TEI's own node selector (Axle's `nodeSelector` does not apply): the CPU image has no arm64 build. |
| `embeddings.resources` | requests `250m` / `512Mi`, limit `2Gi` | TEI's container resources. |
| `embeddings.persistence.enabled` / `.size` / `.storageClass` | `false` / `2Gi` / `""` | The model cache at `/data`. Off: an `emptyDir` (each new pod downloads the model again). On: a PVC `<fullname>-embeddings-cache` and the `Recreate` strategy. |
| `embeddings.probes.{startup,liveness,readiness}` | `10`×`60`, `10`×`3`, `5`×`3` | `periodSeconds` × `failureThreshold`; the startup probe allows 10 min for the first download. |

When enabled, the chart supplies provider, endpoint and model as built-in defaults, through
`AXL_KNOWLEDGE_EMBEDDINGS_PROVIDER`, `_ENDPOINT` and `_MODEL`. For one release it also sets the
deprecated `AXL_FINDINGS_EMBEDDINGS_*` names, so a newer chart with an older image still wires
TEI. They show
as source `default` in Settings and remain editable; saved owner settings override them.
The in-chart TEI endpoint requires no API key. For an external endpoint, configure any required
key through Axle's owner settings API.

| Setting | Value |
|---|---|
| `knowledge.embeddings_provider` | `openai` |
| `knowledge.embeddings_endpoint` | `http://<fullname>-embeddings.<namespace>.svc:8080` |
| `knowledge.embeddings_model` | `BAAI/bge-small-en-v1.5` (`embeddings.model`) |

See [knowledge embeddings](../../../docs/configuration.md#knowledge-embeddings).

## Metrics (`metrics`)

| Value | Default | Meaning |
|---|---|---|
| `metrics.enabled` | `false` | Sets `AXL_METRICS_BIND=0.0.0.0:<port>` and adds a `metrics` container port and a separate `<fullname>-metrics` Service, always `ClusterIP` whatever `service.type` is, labelled `app.kubernetes.io/component: metrics`. The listener serves only `GET /metrics`, without sign-in. |
| `metrics.port` | `9420` | The metrics port, in the container and on the metrics Service. Must differ from `7420`. |
| `metrics.serviceMonitor.enabled` | `false` | Render a prometheus-operator `ServiceMonitor` (`monitoring.coreos.com/v1`) that selects only the metrics Service (by its `component: metrics` label) and scrapes `port: metrics`, `path: /metrics`. Needs `metrics.enabled`; the render fails otherwise. |
| `metrics.serviceMonitor.interval` | `30s` | Scrape interval. |
| `metrics.serviceMonitor.scrapeTimeout` | `""` | Scrape timeout; empty leaves Prometheus's default. |
| `metrics.serviceMonitor.labels` | `{}` | Extra labels on the ServiceMonitor, such as the `release` label your Prometheus selects by. |
| `metrics.serviceMonitor.namespace` | `""` | Namespace the ServiceMonitor is created in; empty is the release namespace. |
| `metrics.serviceMonitor.namespaceSelector` | `{}` | The ServiceMonitor's `namespaceSelector`; empty selects only the release namespace. |
| `metrics.prometheusRule.enabled` | `false` | Render a prometheus-operator `PrometheusRule` (`monitoring.coreos.com/v1`) with the alerts `AxleSlowRoute`, `AxleDbPoolSaturated`, `AxleBackgroundJobFailing`, `AxleOutboxRelayFailing` and `AxleDown`. Needs `metrics.enabled`; the render fails otherwise. |
| `metrics.prometheusRule.namespace` | `""` | Namespace the PrometheusRule is created in; empty is the release namespace. |
| `metrics.prometheusRule.labels` | `{}` | Extra labels on the PrometheusRule, such as the `release` label your Prometheus selects rules by. |
| `metrics.prometheusRule.alertLabels` | `{}` | Extra labels on every alert, for Alertmanager routing. |
| `metrics.prometheusRule.selector` | `""` | Label matchers that pick this release's series in every expression; empty is `job="<fullname>-metrics",namespace="<release namespace>"`, what the chart's ServiceMonitor produces. |
| `metrics.prometheusRule.runbookBaseUrl` | the GitHub `docs/monitoring.md` | Each alert's `runbook_url` is `<runbookBaseUrl>#<alert name in lower case>`. |
| `metrics.prometheusRule.rules.<alert>` | see `values.yaml` | Per alert (`slowRoute`, `dbPoolSaturated`, `backgroundJobFailing`, `outboxRelayFailing`, `down`): `enabled`, `for`, `severity`, and where it applies `threshold` (seconds), `window`, `routes`/`excludeRoutes` and `excludeLoops`. |
| `metrics.prometheusRule.additionalRules` | `[]` | More rules, appended to the `axle` group as written. |

The main Service (whatever its `service.type`) and the ingress never carry the metrics port, so a `LoadBalancer` or `NodePort` Service does not expose it. An `extraEnv` entry named
`AXL_METRICS_BIND` overrides the chart's value. Example values are in the
[Kubernetes guide](../../../docs/deploy/kubernetes.md#metrics); the alerts, their defaults and
runbooks, and the Grafana dashboard are in [Monitoring](../../../docs/monitoring.md).

## UI sign-in (`ui`)

`ui` controls how a human signs in to the web UI. Agents are not affected: MCP and `/v1`
always need a bearer token, from **Connect a machine** or `kubectl exec … axl token create`.

```yaml
ui:
  auth:
    mode: secret            # secret | none | trustedHeader  (AXL_UI_AUTH)
    secret:                 # mode: secret only
      existingSecret: ""    # use an existing Secret instead of creating one
      key: admin-secret     # key inside that Secret
      value: ""             # optional fixed value (16+ chars); empty = generated once, kept on upgrade
    trustedHeader:          # mode: trustedHeader only
      name: ""              # header your auth proxy sets (AXL_TRUSTED_HEADER); required
  allowedHosts: []          # extra Host names (AXL_ALLOWED_HOSTS)
  cookieSecure: null        # AXL_COOKIE_SECURE; null = on when the ingress has TLS
```

- The chart creates a Secret only for `mode: secret` without `existingSecret`. Each mode
  sets only its own variables: `AXL_ADMIN_SECRET` for `secret` and `AXL_TRUSTED_HEADER` for
  `trustedHeader`.
- `AXL_ALLOWED_HOSTS` is always the in-cluster service names (`<svc>`, `<svc>.<ns>`,
  `<svc>.<ns>.svc`, `<svc>.<ns>.svc.cluster.local`), plus the `ingress.hosts[*].host` values
  and `ui.allowedHosts`, with duplicates removed. `localhost` is always allowed, so
  `kubectl port-forward` works. The list is enforced only when the UI has no sign-in, where
  it blocks DNS-rebinding attacks.
- The render fails with a clear message when values conflict: `secret.value` together
  with `existingSecret`, a `secret.value` shorter than 16 characters, `trustedHeader` mode
  without a `name`, or a `trustedHeader.name` set in another mode. The old top-level
  `adminSecret`, `trustedHeader` and `cookieSecure` keys are rejected.

### GitOps or Pulumi: `secret` with `existingSecret`

`helm template` cannot look up a Secret the chart generated, so a GitOps or Pulumi render
would get a new secret every time. Create the Secret yourself and point the chart at it:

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

### Internal only: `none`

Use this only when the UI can be reached solely over a VPN, a tailnet or an authenticating
proxy. Anyone who reaches it acts as the human, and the install notes print a warning.
Every POST still needs the CSRF token of an anonymous session, and only allowlisted `Host`
names are served.

```yaml
ui:
  auth:
    mode: none
  allowedHosts:
    - axle.tailnet-1234.ts.net   # the name you browse to, if it is not an ingress host
```

### oauth2-proxy: `trustedHeader`

Put [oauth2-proxy](https://oauth2-proxy.github.io/oauth2-proxy/) in front of the ingress and
have it pass the signed-in user. The proxy must also strip that header from client
requests. Route all UI traffic through it and block direct access to the pod or service
(for example with a NetworkPolicy). Without an ingress the install notes print a warning,
because a client that reaches the pod directly can forge the header.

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

`bash tests/helm.sh` renders every mode and checks the variables, the Secret, the schema
rejections, the merged allowed hosts and the metrics wiring (Service, ServiceMonitor and
PrometheusRule).
