# Monitoring

Axle exposes Prometheus metrics on a port of its own. This guide turns them on, lists every
series, sets up the Helm chart's `ServiceMonitor` and alert rules, gives a runbook for each
alert, and imports the Grafana dashboard. Everything here is opt-in: with nothing set, Axle
opens no metrics port and the chart renders no monitoring objects.

- [Enable metrics](#enable-metrics)
- [Series reference](#series-reference)
- [Scraping with the prometheus-operator](#scraping-with-the-prometheus-operator)
- [Alert rules](#alert-rules)
- [Runbooks](#runbooks)
- [Grafana dashboard](#grafana-dashboard)

## Enable metrics

Set `AXL_METRICS_BIND` to an address, for example `0.0.0.0:9420`. The server then opens a
second listener that answers only `GET /metrics` in OpenMetrics text. It has **no sign-in**,
so keep it off the public ingress: scrape it from inside the cluster or a private network.
[Configuration: Metrics](configuration.md#metrics) has the details and
[Security: metrics](security.md#metrics) the exposure.

With the Helm chart, set `metrics.enabled`:

```yaml
metrics:
  enabled: true     # AXL_METRICS_BIND=0.0.0.0:<port>, a `metrics` container port and Service
  port: 9420
```

The chart puts the port on its own `<release>-axle-metrics` Service, always `ClusterIP`; the
main Service and the ingress never carry it. Check it from inside the cluster:

```sh
kubectl -n axle run curl --rm -it --image=curlimages/curl --restart=Never -- \
  curl -s http://axle-metrics:9420/metrics | head
```

## Series reference

Every name starts `axl_`; counters end `_total`. Label values come from fixed sets. The
leader exposes the stored-state gauges (marked *leader*), read at most every 15 seconds
(`axl_table_rows` every 50 seconds); every replica exposes the rest. Counters restart at
zero with the server. [Configuration: Metrics](configuration.md#metrics) has the full notes
on each series, including bucket boundaries.

### Requests and the store

| Series | Type | Labels | Meaning |
|---|---|---|---|
| `axl_http_request_seconds` | histogram (5 ms … 10 s, with 1.5 s and 5 s) | `route` (matched pattern, such as `/ui/tasks/{id}`, or `unmatched`), `method`, `status` | Time from request to response headers. A stream (`/ui/live`, `/v1/events`, `/mcp`) counts only until it opens. |
| `axl_store_calls_per_request` | histogram (1 … 1000) | `route` | Store calls one request made. A route whose count climbs is reading in a loop. |
| `axl_store_query_seconds` | histogram (0.5 ms … 2.5 s) | `method` (a `Store` method) | Time of each database operation, failed ones included. The largest family, about 2,100 series once every method has run. |

### Database pool

| Series | Type | Labels | Meaning |
|---|---|---|---|
| `axl_db_pool_acquire_seconds` | histogram (0.1 ms … 5 s) | | Wait for a pool connection before an operation's first statement. Does not include SQLite's write lock (that shows in `axl_store_query_seconds`). |
| `axl_db_pool_connections` | gauge | `state` (`in_use`, `idle`) | Connections the pool holds at the scrape. |
| `axl_db_pool_size` | gauge | | The pool's cap: `AXL_DB_POOL_SIZE`, or sqlx's default of 10. |
| `axl_runtime_worker_threads` | gauge | | Async runtime threads: `AXL_WORKER_THREADS`, or one per core. |
| `axl_table_rows` | gauge, *leader* | `table` (`outbox`, `messages`, `message_recipients`, `task_events`, `wake_attempts`) | Rows in the tables that grow with use (a live-row estimate on PostgreSQL). |
| `axl_sqlite_wal_bytes` | gauge | | SQLite only: the write-ahead log's size. Steady growth means checkpoints cannot finish. |

### Background jobs

| Series | Type | Labels | Meaning |
|---|---|---|---|
| `axl_tick_seconds` | histogram (1 ms … 30 s) | `loop` (`wake`, `autonomy`, `handoff`, `delivery_engine`, `outbox_relay`, `autonomy_snapshot`, `outbox_prune`) | Time of one pass of a background job. |
| `axl_tick_errors_total` | counter | `loop` | Passes that failed (each is also logged). Every loop is listed from the start at `0`. |
| `axl_leader` | gauge | | `1` on the replica running the background loops. |
| `axl_scrape_errors_total` | counter | | Database reads for the *leader* gauges that failed during a scrape. |

### Sessions, streams and tasks

| Series | Type | Labels | Meaning |
|---|---|---|---|
| `axl_build_info` | gauge (info), always `1` | `version` | The running `axl` version. |
| `axl_sse_subscribers` | gauge | `stream` (`ui`, `v1`) | Open event streams: web UI pages and agent bridges. |
| `axl_sessions_live` | gauge, *leader* | | Sessions with a heartbeat in the last 90 seconds. |
| `axl_tasks` | gauge, *leader* | `status` | Tasks by status, every project. |
| `axl_wake_queue_depth` | gauge, *leader* | | Tasks waiting for a wake to hand them to a session. |
| `axl_pending_wakes` | gauge, *leader* | | Wakes held back until their session can take them. |
| `axl_wakes_total` | counter | `trigger`, `outcome` | Wake attempts, by cause and result. |
| `axl_handoffs` | gauge, *leader* | `state` | Live session handoffs, plus those finished in the last 24 hours. |
| `axl_handoff_transitions_total` | counter | `to` | Handoffs moved to a state. |
| `axl_delegations_open` | gauge, *leader* | `status` (`active`, `quiet`, `lost`) | Open subagent delegations. |
| `axl_autonomy_held_tasks` | gauge | `reason` | Tasks the last autonomy pass did not move, by the hold that stopped each. |
| `axl_autonomy_actions_total` | counter | `action` (`nudged`, `blocked`, `routed`) | What autonomy passes did. |
| `axl_account_limit_used_percent` | gauge, *leader* | `host`, `harness`, `account`, `window_minutes` | The latest use of each harness login's rate-limit window, `0`–`100`. |
| `axl_human_unread` | gauge, *leader* | | Unread messages in the owner's inbox. |
| `axl_github_requests_total` | counter | `result` (`sent`, `not_modified`) | Conditional GitHub reads. |
| `axl_github_request_seconds` | histogram | `endpoint` | Time each GitHub API request took until its response headers, in the `axl_http_request_seconds` buckets. `endpoint` is a closed set named at each send site, never a URL: `graphql` and `rest` (the delivery engine's reads), `app_token` (a GitHub App installation token mint), and the GitHub client's `rest_get`, `graphql`, `close_issue`, `link_issue`, `retarget`, `labels`, `stack`, `comment`, `merge_async`, `merge_result` and `merge_sync`. |
| `axl_webhook_process_seconds` | histogram | `result` | Time from a forge webhook delivery's receipt to each settle of its queued work, in buckets from 0.1 s to an hour. `result` is `done`, `retry` (failed, tried again after a backoff) or `dead` (failed 8 times, given up). |
| `axl_github_rate_limit_remaining` | gauge | | GitHub's remaining rate limit on the last response that carried it. |

## Scraping with the prometheus-operator

With the prometheus-operator's CRDs installed (for example by kube-prometheus-stack), the
chart can render a `ServiceMonitor` that scrapes the metrics Service:

```yaml
metrics:
  enabled: true
  serviceMonitor:
    enabled: true
    interval: 30s
    scrapeTimeout: 10s          # empty: Prometheus's default
    labels:
      release: kube-prometheus-stack   # whatever your Prometheus selects ServiceMonitors by
    namespace: ""               # where the ServiceMonitor lives; empty: the release namespace
    namespaceSelector: {}       # empty: the release namespace; e.g. {any: true}
```

`serviceMonitor.enabled` without `metrics.enabled` fails the render. Without the operator,
leave it off and add a scrape job for `<release>-axle-metrics.<namespace>.svc:9420`.

## Alert rules

`metrics.prometheusRule.enabled` renders a `PrometheusRule` with the alerts below, in one
group named `axle`. It needs `metrics.enabled` (the render fails otherwise) but not the
ServiceMonitor. Each alert can be turned off on its own; with all of them off and no
`additionalRules`, no PrometheusRule is rendered.

| Alert | Fires when | Default for | Severity |
|---|---|---|---|
| [`AxleSlowRoute`](#axleslowroute) | The p95 of a UI or API route's `axl_http_request_seconds` over 5 minutes is above **1.5 s** | 10m | warning |
| [`AxleDbPoolSaturated`](#axledbpoolsaturated) | The p95 of `axl_db_pool_acquire_seconds` over 5 minutes, on one replica, is above **250 ms** | 10m | warning |
| [`AxleBackgroundJobFailing`](#axlebackgroundjobfailing) | `increase(axl_tick_errors_total[15m]) > 0` for a loop other than `outbox_relay` | 15m | warning |
| [`AxleOutboxRelayFailing`](#axleoutboxrelayfailing) | `increase(axl_tick_errors_total{loop="outbox_relay"}[5m]) > 0` on one replica | 5m | critical |
| [`AxleDown`](#axledown) | `up == 0` for Axle's scrape target, or the target is missing | 5m | critical |

Each alert carries `summary`, `description` and a `runbook_url` that points at its section
below. The error alerts use the same span for the window and for `for`, so one isolated
failure never fires them: they need failures in window after window.

`AxleSlowRoute` measures routes matching `/ui.*|/v1/.*` and leaves out the ones that stream
or move a whole database: `/ui/live` and `/v1/events` (SSE), `/mcp` (Streamable HTTP),
`/v1/admin/backup`, `/v1/admin/export` and `/v1/admin/import`. Axle has no long-poll routes:
the device-flow polls (`/v1/login/poll`, `/v1/admin/grant/poll`) answer at once.

Every expression selects this release's series with
`job="<release>-axle-metrics",namespace="<release namespace>"`, the labels the chart's
ServiceMonitor produces. If another scrape job collects Axle, set `selector` to its matchers.

Every value can be overridden:

```yaml
metrics:
  prometheusRule:
    enabled: true
    namespace: ""             # where the PrometheusRule lives; empty: the release namespace
    labels:
      release: kube-prometheus-stack   # whatever your Prometheus selects rules by
    alertLabels: {}           # added to every alert, e.g. {team: platform}
    selector: ""              # e.g. 'job="axle"'; empty: the chart's metrics Service
    runbookBaseUrl: https://github.com/ReyemTech/axle/blob/main/docs/monitoring.md
    rules:
      slowRoute:
        enabled: true
        threshold: 1.5        # seconds
        window: 5m            # the rate() window
        for: 10m
        severity: warning
        routes: "/ui.*|/v1/.*"
        excludeRoutes: "/ui/live|/v1/events|/v1/admin/(backup|export|import)|/mcp.*"
      dbPoolSaturated:
        enabled: true
        threshold: 0.25       # seconds
        window: 5m
        for: 10m
        severity: warning
      backgroundJobFailing:
        enabled: true
        window: 15m
        for: 15m
        severity: warning
        excludeLoops: "outbox_relay"   # it has its own alert
      outboxRelayFailing:
        enabled: true
        window: 5m
        for: 5m
        severity: critical
      down:
        enabled: true
        for: 5m
        severity: critical
    additionalRules: []       # more rules, appended to the group as written
```

Keep each `window` at least four scrape intervals long (2 minutes at the default 30 s), or
`rate()` has too few samples. A latency threshold that falls on a bucket boundary is exact;
the defaults (1.5 s, and 250 ms between the 100 ms and 500 ms pool buckets) are estimated
by linear interpolation inside the bucket, as `histogram_quantile` always does.

Without the operator, render the rules once and load the `spec` into a plain Prometheus
rules file:

```sh
helm template axle deploy/helm/axle -n axle \
  --set metrics.enabled=true --set metrics.prometheusRule.enabled=true \
  -s templates/prometheusrule.yaml | yq '.spec' > axle-rules.yaml
promtool check rules axle-rules.yaml
```

## Runbooks

Start every investigation in the same three places:

1. **The slow request log.** A web UI request slower than `AXL_SLOW_REQUEST_MS` (default
   one second) logs one `axl: slow ui request` line with the store time, the pool wait and
   the slowest store methods ([Configuration: Slow UI requests](configuration.md#slow-ui-requests)).
   `kubectl -n axle logs deploy/axle | grep 'slow ui request'`.
2. **The slowest store methods**, in Prometheus or the dashboard's *Store query p95* panel:

   ```promql
   topk(10, histogram_quantile(0.95, sum by (method, le) (rate(axl_store_query_seconds_bucket[5m]))))
   ```

3. **The pool**: `axl_db_pool_connections{state="in_use"}` against `axl_db_pool_size`, and
   `axl_db_pool_acquire_seconds`.

The web UI's [Server health](web-ui.md#server-health) page (`/ui/admin/health`, linked
from Settings) gathers these readings for the last hour without Prometheus: per-route
p50/p95/p99 and store calls per request, the pool and its acquire wait, each background
loop's last pass and errors, and the recent slow requests with their slowest store methods.
It keeps them in memory, so it works with `AXL_METRICS_BIND` unset and starts empty after a
restart.

### AxleSlowRoute

**What it means.** One UI or API route's 95th percentile latency has stayed above the
threshold (1.5 s) for 10 minutes. The alert names the route pattern. Users of the web UI
see slow pages; agents see slow tool calls.

**What to check first.**

1. The slow request log for that route: does `store` account for most of `total`? If
   `outside_store` dominates, the time goes to rendering or another network call.
2. `axl_store_calls_per_request{route="<route>"}`. A count that climbed with the data
   (hundreds of calls) means the handler reads in a loop; the `top` field of the slow line
   names the method.
3. The slowest store methods. One slow method on every route points at the database
   (a missing index, a large table: see `axl_table_rows`), not at the route.
4. `acquire_wait` in the slow line and `axl_db_pool_acquire_seconds`. A high wait means the
   pool is exhausted; see [AxleDbPoolSaturated](#axledbpoolsaturated).

[Server health](web-ui.md#server-health) shows the same per-route p95 and store calls per
request for the last 15 minutes and hour, and the recent slow requests with their `top`
methods, for the replica that serves the page.

### AxleDbPoolSaturated

**What it means.** On one replica, operations have waited more than 250 ms (p95) for a
database connection for 10 minutes. Every request and background job on that replica slows
down by at least that much.

**What to check first.**

1. `axl_db_pool_connections{state="in_use"}` against `axl_db_pool_size`. In use at the cap
   means operations queue: either they hold connections too long or there are too many.
2. The slowest store methods. One slow method holding connections (a long transaction, a
   table scan) starves the rest; fixing it frees the pool.
3. `axl_store_calls_per_request`: a route making hundreds of calls per request takes a
   connection for each.
4. The pool size. Raise `AXL_DB_POOL_SIZE` only if the database has the connections to
   spare (on PostgreSQL, `max_connections` across every client). On SQLite a larger pool
   does not help writes: they wait on SQLite's single write lock, which shows in
   `axl_store_query_seconds`, not here.

[Server health](web-ui.md#server-health) shows the pool's size, in-use connections and
acquire-wait p95 for the replica that serves the page.

### AxleBackgroundJobFailing

**What it means.** A background loop (`wake`, `autonomy`, `handoff`, `delivery_engine`,
`autonomy_snapshot` or `outbox_prune`) has failed in every 15-minute window for 15 minutes.
Depending on the loop: wakes stop going out, autonomy stops nudging and routing, handoffs
stop expiring, pull requests stop moving through delivery, other replicas show a stale
autonomy status, or the outbox stops being pruned.

**What to check first.**

1. The server log: every failed pass logs its error. Search for the loop name.
2. Whether the database is reachable and has room (disk, connections): `AxleDown`,
   `AxleDbPoolSaturated` and the `/readyz` probe.
3. `axl_tick_seconds{loop="<loop>"}`: passes that hit 30 s are timing out on a slow query
   or, for `delivery_engine`, on the network to GitHub.
4. For `delivery_engine`, the engine page in the web UI and
   [Delivery engine](engine.md); a GitHub job that failed is retried by the queue and does
   not count here.

[Server health](web-ui.md#server-health) lists each loop's last pass, its duration and its
failed passes in the last hour (on the leader replica; the others read `never` for the
loops only the leader runs).

### AxleOutboxRelayFailing

**What it means.** On one replica, the relay that reads the event outbox has kept failing
for 5 minutes. Web UI pages and agent bridges connected to that replica stop getting live
updates from other replicas (pages look frozen until reloaded; agents learn of new messages
late). Stored state is safe: events are hints, and inboxes and tasks are re-read.

**What to check first.**

1. The replica's log for the relay's error.
2. The database connection from that replica: the relay reads the outbox every 1.5 s on
   SQLite and on each notification on PostgreSQL, so a broken database connection shows
   here first. `AxleDbPoolSaturated` on the same replica points at the pool.
3. `axl_table_rows{table="outbox"}`: a very large outbox makes each read slow. Set
   `AXL_OUTBOX_RETENTION_DAYS` to prune it.
4. Restarting the pod reconnects the relay; if errors come back, the cause is in the
   database.

[Server health](web-ui.md#server-health) shows the `outbox_relay` loop's last pass and
errors, and the outbox's row count.

### AxleDown

**What it means.** Prometheus has not scraped Axle's metrics endpoint for 5 minutes, or
no longer has the target at all. Either Axle is down, or Prometheus cannot reach the port.

**What to check first.**

1. Whether the pod runs and is ready: `kubectl -n axle get pods`, `kubectl -n axle describe
   pod <pod>`, and the `/readyz` probe. A crash loop's log says why (often the database URL
   or a migration).
2. Prometheus's *Targets* page: is the target listed, and with what error? If it is missing,
   check that `metrics.enabled` and `metrics.serviceMonitor.enabled` are on and that the
   ServiceMonitor carries the label your Prometheus selects by (`serviceMonitor.labels`).
3. A NetworkPolicy that blocks Prometheus from port 9420.
4. If Axle is scraped by another job, set `metrics.prometheusRule.selector` to that job's
   labels, or this alert fires on series that never exist.

## Grafana dashboard

[`deploy/grafana/axle.json`](../deploy/grafana/axle.json) is a dashboard with:

- the running version, live sessions and SSE subscribers;
- request latency p50, p95 and p99 by route, and requests per second by status;
- store calls per request by route (p95 and mean);
- the 10 slowest and the 10 most called store methods;
- pool acquire wait (p50, p95, p99) and pool connections against the pool size;
- rows in the growing tables;
- tick duration and tick errors by loop.

Import it in Grafana under **Dashboards → New → Import**: upload the file, pick your
Prometheus data source and save. The `Data source`, `Namespace`, `Job` and `Route`
variables at the top filter every panel. With kube-prometheus-stack's dashboard sidecar,
put the file in a ConfigMap labelled `grafana_dashboard: "1"`:

```sh
kubectl -n monitoring create configmap axle-dashboard --from-file=axle.json=deploy/grafana/axle.json
kubectl -n monitoring label configmap axle-dashboard grafana_dashboard=1
```
