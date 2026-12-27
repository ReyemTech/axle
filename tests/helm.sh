#!/usr/bin/env bash
# Lints and renders the Helm chart and asserts the rendered manifests. Needs helm and yq.
set -euo pipefail

cd "$(dirname "$0")/.."
CHART=deploy/helm/axle

fail() { echo "FAIL: $*" >&2; exit 1; }
expect() { [ "$1" = "$2" ] || fail "$3: expected '$2', got '$1'"; }

helm lint "$CHART"
helm lint "$CHART" -f "$CHART/ci/metrics-values.yaml"
helm lint "$CHART" -f "$CHART/ci/postgres-ha-values.yaml"
helm lint "$CHART" -f "$CHART/ci/fleet-node-values.yaml"

# kind of every document, and one document selected by kind
render() { helm template t "$CHART" "$@"; }
# doc and count leave out the TEI embeddings and fleet node objects (asserted on their own,
# near the end)
axle_only='((.metadata.labels."app.kubernetes.io/component" // "") != "embeddings" and (.metadata.labels."app.kubernetes.io/component" // "") != "fleet-node")'
doc() { local kind="$1"; shift; render "$@" | yq "select(.kind == \"$kind\" and $axle_only)"; }
count() { local kind="$1"; shift; render "$@" | yq "select(.kind == \"$kind\" and $axle_only) | .kind" | grep -c "^$kind\$" || true; }

probes() {
  local f="$1"; shift
  local d; d="$(doc Deployment -f "$f" "$@")"
  expect "$(echo "$d" | yq '.spec.template.spec.containers[0].livenessProbe.httpGet.path')" /healthz "$f liveness path"
  expect "$(echo "$d" | yq '.spec.template.spec.containers[0].readinessProbe.httpGet.path')" /readyz "$f readiness path"
  expect "$(echo "$d" | yq '.spec.template.spec.containers[0].livenessProbe.httpGet.port')" 7420 "$f liveness port"
  expect "$(echo "$d" | yq '.spec.replicas')" "$(yq '.replicaCount // 1' "$f")" "$f replicas"
  # The startup probe holds liveness off while a long migration runs (10 min by default).
  local c='.spec.template.spec.containers[0]'
  expect "$(echo "$d" | yq "$c.startupProbe.httpGet.path")" /healthz "$f startup path"
  expect "$(echo "$d" | yq "$c.startupProbe.httpGet.port")" 7420 "$f startup port"
  expect "$(echo "$d" | yq "$c.startupProbe.periodSeconds")" 10 "$f startup period"
  expect "$(echo "$d" | yq "$c.startupProbe.failureThreshold")" 60 "$f startup failureThreshold"
  expect "$(echo "$d" | yq "$c.livenessProbe.periodSeconds")" 10 "$f liveness period"
  expect "$(echo "$d" | yq "$c.livenessProbe.failureThreshold")" 3 "$f liveness failureThreshold"
  expect "$(echo "$d" | yq "$c.readinessProbe.periodSeconds")" 5 "$f readiness period"
  expect "$(echo "$d" | yq "$c.readinessProbe.failureThreshold")" 3 "$f readiness failureThreshold"
}

for f in "$CHART"/ci/*.yaml; do
  probes "$f"
done

# Probe timings are values: a slower database gets a longer startup window.
d="$(doc Deployment -f "$CHART/ci/postgres-values.yaml" \
  --set probes.startup.periodSeconds=15 --set probes.startup.failureThreshold=120 \
  --set probes.liveness.failureThreshold=5 --set probes.readiness.periodSeconds=7)"
c='.spec.template.spec.containers[0]'
expect "$(echo "$d" | yq "$c.startupProbe.periodSeconds")" 15 "startup period override"
expect "$(echo "$d" | yq "$c.startupProbe.failureThreshold")" 120 "startup failureThreshold override"
expect "$(echo "$d" | yq "$c.livenessProbe.failureThreshold")" 5 "liveness failureThreshold override"
expect "$(echo "$d" | yq "$c.readinessProbe.periodSeconds")" 7 "readiness period override"
if render -f "$CHART/ci/postgres-values.yaml" --set probes.startup.failureThreshold=0 >/dev/null 2>&1; then
  fail "a zero startup failureThreshold rendered"
fi

# migrations.initContainer: `axl migrate` before the server in postgres mode (on by
# default), with the server's database env and security context; never with sqlite
P="$CHART/ci/postgres-values.yaml"
init='.spec.template.spec.initContainers'
d="$(doc Deployment -f "$P" --set database.migrateUrlKey=owner-url)"
expect "$(echo "$d" | yq "$init | length")" 1 "postgres has the migrate init container by default"
expect "$(echo "$d" | yq "$init[0].name")" migrate "init container name"
expect "$(echo "$d" | yq "$init[0].args | join(\" \")")" migrate "init container runs axl migrate"
expect "$(echo "$d" | yq "$init[0].image")" "$(echo "$d" | yq '.spec.template.spec.containers[0].image')" "init container image"
expect "$(echo "$d" | yq "$init[0].env[] | select(.name == \"DATABASE_URL\") | .valueFrom.secretKeyRef.name")" \
  axle-db "init container database secret"
expect "$(echo "$d" | yq "$init[0].env[] | select(.name == \"AXL_MIGRATE_DATABASE_URL\") | .valueFrom.secretKeyRef.key")" \
  owner-url "init container owner URL"
expect "$(echo "$d" | yq "$init[0].securityContext.readOnlyRootFilesystem")" true "init container readOnlyRootFilesystem"
expect "$(echo "$d" | yq "$init[0] | has(\"livenessProbe\")")" false "init container has no probe"
expect "$(doc Deployment -f "$P" | yq "$init[0].env[] | select(.name == \"AXL_MIGRATE_DATABASE_URL\")")" \
  "" "init container has no owner URL without migrateUrlKey"
expect "$(doc Deployment -f "$P" --set resources.limits.memory=256Mi | yq "$init[0].resources.limits.memory")" \
  256Mi "init container resources follow the server's"
expect "$(doc Deployment -f "$P" --set 'extraEnv[0].name=AXL_MIGRATE_DATABASE_URL' --set 'extraEnv[0].value=postgres://owner@db/axle' \
  | yq "$init[0].env[] | select(.name == \"AXL_MIGRATE_DATABASE_URL\") | .value")" \
  postgres://owner@db/axle "init container gets extraEnv (a migration URL set there)"
expect "$(doc Deployment -f "$P" --set migrations.initContainer.enabled=false | yq "$init")" null \
  "no init container when disabled"
expect "$(doc Deployment -f "$CHART/ci/sqlite-values.yaml" | yq "$init")" null "no init container with sqlite"

# sqlite: PVC, Recreate, URL on /data
f="$CHART/ci/sqlite-values.yaml"
expect "$(count PersistentVolumeClaim -f "$f")" 1 "sqlite PVC count"
expect "$(doc PersistentVolumeClaim -f "$f" | yq '.metadata.annotations."argocd.argoproj.io/sync-options"')" Prune=false \
  "sqlite PVC survives an Argo CD prune"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.type')" Recreate "sqlite strategy"
expect "$(doc Deployment -f "$f" | yq '.spec.template.spec.containers[0].env[] | select(.name == "DATABASE_URL") | .value')" \
  "sqlite:///data/axl.db" "sqlite DATABASE_URL"
expect "$(doc Deployment -f "$f" | yq '.spec.template.spec.securityContext.fsGroup')" 65532 "sqlite fsGroup"
expect "$(doc Deployment -f "$f" | yq '.spec.template.spec.containers[0].securityContext.readOnlyRootFilesystem')" true "readOnlyRootFilesystem"

# postgres: no PVC, RollingUpdate maxSurge 1 / maxUnavailable 0, URL from the named secret
f="$CHART/ci/postgres-values.yaml"
expect "$(count PersistentVolumeClaim -f "$f")" 0 "postgres PVC count"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.type')" RollingUpdate "postgres strategy"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.rollingUpdate.maxSurge')" 1 "postgres maxSurge"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.rollingUpdate.maxUnavailable')" 0 "postgres maxUnavailable"
expect "$(count PodDisruptionBudget -f "$f")" 0 "no PDB with one replica"
expect "$(doc Deployment -f "$f" | yq '.spec.template.spec.topologySpreadConstraints')" null "no spread with one replica"

# postgres with 3 replicas: PDB, surge rollout, soft spread across nodes
f="$CHART/ci/postgres-ha-values.yaml"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.rollingUpdate.maxSurge')" 1 "ha maxSurge"
expect "$(doc Deployment -f "$f" | yq '.spec.strategy.rollingUpdate.maxUnavailable')" 0 "ha maxUnavailable"
pdb="$(doc PodDisruptionBudget -f "$f")"
expect "$(echo "$pdb" | yq '.spec.minAvailable')" 1 "ha PDB minAvailable"
expect "$(echo "$pdb" | yq '.spec.selector.matchLabels | to_json(0)')" \
  "$(doc Deployment -f "$f" | yq '.spec.selector.matchLabels | to_json(0)')" "ha PDB selects the pods"
spread="$(doc Deployment -f "$f" | yq '.spec.template.spec.topologySpreadConstraints[0]')"
expect "$(echo "$spread" | yq '.topologyKey')" kubernetes.io/hostname "ha spread key"
expect "$(echo "$spread" | yq '.whenUnsatisfiable')" ScheduleAnyway "ha spread is soft"
expect "$(echo "$spread" | yq '.labelSelector.matchLabels | to_json(0)')" \
  "$(doc Deployment -f "$f" | yq '.spec.selector.matchLabels | to_json(0)')" "ha spread selects the pods"
url="$(doc Deployment -f "$f" | yq '.spec.template.spec.containers[0].env[] | select(.name == "DATABASE_URL") | .valueFrom.secretKeyRef')"
expect "$(echo "$url" | yq '.name')" axle-db "postgres secret name"
expect "$(echo "$url" | yq '.key')" DATABASE_URL "postgres secret key"
migrate_env='.spec.template.spec.containers[0].env[] | select(.name == "AXL_MIGRATE_DATABASE_URL")'
expect "$(doc Deployment -f "$f" | yq "$migrate_env")" "" "single-url postgres has no migration env var"
expect "$(doc Deployment -f "$CHART/ci/sqlite-values.yaml" --set database.migrateUrlKey=owner-url | yq "$migrate_env")" \
  "" "sqlite has no migration env var"
migrate_url="$(doc Deployment -f "$f" --set database.migrateUrlKey=owner-url | yq "$migrate_env | .valueFrom.secretKeyRef")"
expect "$(echo "$migrate_url" | yq '.name')" axle-db "postgres migration secret name"
expect "$(echo "$migrate_url" | yq '.key')" owner-url "postgres migration secret key"

# UI sign-in modes: env vars only for the active mode, the Secret only for a generated one
S="$CHART/ci/sqlite-values.yaml"
env_of() { doc Deployment -f "$S" "$@" | yq '.spec.template.spec.containers[0].env'; }
env_val() { local name="$1"; shift; env_of "$@" | yq ".[] | select(.name == \"$name\") | .value"; }
has_env() { local name="$1"; shift; env_of "$@" | yq "[.[] | select(.name == \"$name\")] | length"; }

# secret (default): generated Secret, referenced by key
expect "$(env_val AXL_UI_AUTH)" secret "default mode"
expect "$(count Secret -f "$S")" 1 "generated admin secret"
expect "$(env_of | yq '.[] | select(.name == "AXL_ADMIN_SECRET") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  t-axle/admin-secret "generated admin secret ref"
expect "$(has_env AXL_TRUSTED_HEADER)" 0 "no trusted header in secret mode"
# secret with an explicit value: rendered into the Secret
expect "$(doc Secret -f "$S" --set ui.auth.secret.value=sixteen-chars-xx | yq '.data.admin-secret' | base64 -d)" \
  sixteen-chars-xx "explicit secret value"
# secret with existingSecret: no Secret, ref to it
expect "$(count Secret -f "$S" --set ui.auth.secret.existingSecret=mine)" 0 "no secret with existingSecret"
expect "$(env_of --set ui.auth.secret.existingSecret=mine --set ui.auth.secret.key=K \
  | yq '.[] | select(.name == "AXL_ADMIN_SECRET") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  mine/K "existing admin secret ref"

# none: no secret, no Secret, a loud warning in the notes
expect "$(env_val AXL_UI_AUTH --set ui.auth.mode=none)" none "none mode"
expect "$(has_env AXL_ADMIN_SECRET --set ui.auth.mode=none)" 0 "no admin secret in none mode"
expect "$(has_env AXL_TRUSTED_HEADER --set ui.auth.mode=none)" 0 "no trusted header in none mode"
expect "$(count Secret -f "$S" --set ui.auth.mode=none)" 0 "no Secret in none mode"
# Helm's install dry-run still probes localhost for cluster capabilities on recent versions.
# Render NOTES.txt through an ordinary temporary template instead, keeping this chart test
# fully client-side while exercising the same note content and values.
NOTES_DIR="$(mktemp -d)"
trap 'rm -rf "$NOTES_DIR"' EXIT
NOTES_CHART="$NOTES_DIR/axle"
cp -R "$CHART" "$NOTES_CHART"
mkdir -p "$NOTES_CHART/files"
mv "$NOTES_CHART/templates/NOTES.txt" "$NOTES_CHART/files/NOTES.txt"
cat > "$NOTES_CHART/templates/notes-test.yaml" <<'EOF'
apiVersion: v1
kind: ConfigMap
metadata:
  name: notes-test
data:
  notes: |-
{{ tpl (.Files.Get "files/NOTES.txt") . | indent 4 }}
EOF
notes() { helm template t "$NOTES_CHART" -f "$S" "$@" | yq '.data.notes'; }
has() { [[ "$1" == *"$2"* ]]; }
notes_output="$(notes --set ui.auth.mode=none)"
has "$notes_output" "WARNING: ui.auth.mode=none" || fail "none mode warning missing from NOTES"
notes_output="$(notes)"
if has "$notes_output" WARNING; then fail "secret mode printed a warning"; fi

# trustedHeader: the header, no secret, no Secret; warns without an ingress
TH=(--set ui.auth.mode=trustedHeader --set ui.auth.trustedHeader.name=X-Auth-Request-Email)
expect "$(env_val AXL_UI_AUTH "${TH[@]}")" trusted-header "trustedHeader mode"
expect "$(env_val AXL_TRUSTED_HEADER "${TH[@]}")" X-Auth-Request-Email "trusted header name"
expect "$(has_env AXL_ADMIN_SECRET "${TH[@]}")" 0 "no admin secret in trustedHeader mode"
expect "$(count Secret -f "$S" "${TH[@]}")" 0 "no Secret in trustedHeader mode"
notes_output="$(notes "${TH[@]}")"
has "$notes_output" "WARNING: ui.auth.mode=trustedHeader without an ingress" || fail "trustedHeader warning missing"
notes_output="$(notes "${TH[@]}" --set ingress.enabled=true --set 'ingress.hosts[0].host=a.example.com')"
if has "$notes_output" WARNING; then
  fail "trustedHeader behind an ingress printed a warning"
fi

# allowed hosts: service names + ingress hosts + ui.allowedHosts, deduplicated
expect "$(env_val AXL_ALLOWED_HOSTS --set ingress.enabled=true \
  --set 'ingress.hosts[0].host=axle.example.com' --set 'ingress.hosts[1].host=axle.internal' \
  --set 'ui.allowedHosts[0]=axle.internal' --set 'ui.allowedHosts[1]=10.0.0.7')" \
  "t-axle,t-axle.default,t-axle.default.svc,t-axle.default.svc.cluster.local,axle.example.com,axle.internal,10.0.0.7" \
  "allowed hosts merge"
expect "$(env_val AXL_ALLOWED_HOSTS --namespace ops)" \
  "t-axle,t-axle.ops,t-axle.ops.svc,t-axle.ops.svc.cluster.local" "allowed hosts namespace"

# cookieSecure: auto from ingress TLS, or forced
expect "$(env_val AXL_COOKIE_SECURE)" false "cookie not secure without TLS"
expect "$(env_val AXL_COOKIE_SECURE --set ingress.enabled=true --set 'ingress.hosts[0].host=a' \
  --set 'ingress.tls[0].secretName=t' --set 'ingress.tls[0].hosts[0]=a')" true "cookie secure with TLS"
expect "$(env_val AXL_COOKIE_SECURE --set ui.cookieSecure=true)" true "cookie secure forced"

# trustedProxyHeader: AXL_TRUSTED_PROXY_HEADER defaults to X-Forwarded-For with an ingress
expect "$(has_env AXL_TRUSTED_PROXY_HEADER)" 0 "no trusted proxy header without an ingress"
expect "$(env_val AXL_TRUSTED_PROXY_HEADER --set ingress.enabled=true)" X-Forwarded-For \
  "trusted proxy header defaults with an ingress"
expect "$(env_val AXL_TRUSTED_PROXY_HEADER --set ingress.enabled=true --set trustedProxyHeader=X-Real-IP)" \
  X-Real-IP "explicit trustedProxyHeader wins"
expect "$(env_val AXL_TRUSTED_PROXY_HEADER --set trustedProxyHeader=X-Real-IP)" X-Real-IP \
  "explicit trustedProxyHeader without an ingress"
expect "$(has_env AXL_TRUSTED_PROXY_HEADER --set ingress.enabled=true --set trustedProxyHeader=)" 0 \
  "empty trustedProxyHeader disables the default"

# publicUrl: AXL_PUBLIC_URL is explicit, else derived from the first ingress host, else absent
expect "$(has_env AXL_PUBLIC_URL)" 0 "no AXL_PUBLIC_URL by default"
expect "$(env_val AXL_PUBLIC_URL --set ingress.enabled=true --set 'ingress.hosts[0].host=axle.example.com' \
  --set 'ingress.tls[0].hosts[0]=axle.example.com')" https://axle.example.com "AXL_PUBLIC_URL from TLS ingress"
expect "$(env_val AXL_PUBLIC_URL --set ingress.enabled=true --set 'ingress.hosts[0].host=axle.example.com')" \
  http://axle.example.com "AXL_PUBLIC_URL from plain ingress"
expect "$(env_val AXL_PUBLIC_URL --set publicUrl=https://x.test)" https://x.test "explicit publicUrl"
expect "$(env_val AXL_PUBLIC_URL --set publicUrl=https://x.test --set ingress.enabled=true \
  --set 'ingress.hosts[0].host=axle.example.com')" https://x.test "explicit publicUrl wins over ingress"
expect "$(has_env AXL_PUBLIC_URL --set ingress.enabled=true)" 0 "no AXL_PUBLIC_URL for an ingress without hosts"
expect "$(env_val AXL_PUBLIC_URL --set ingress.enabled=true --set 'ingress.hosts[0].paths[0].path=/' \
  --set 'ingress.hosts[1].host=second.example.com')" http://second.example.com "AXL_PUBLIC_URL skips a hostless ingress entry"
expect "$(has_env AXL_PUBLIC_URL --set ingress.enabled=true --set 'ingress.hosts[0].paths[0].path=/')" 0 \
  "no AXL_PUBLIC_URL when no ingress entry has a host"

# Threads and pool: nothing renders unless set (0 is a valid minimum), on web and worker pods
for v in AXL_WORKER_THREADS AXL_DB_POOL_SIZE AXL_DB_MIN_CONNECTIONS AXL_DB_IDLE_TIMEOUT_SECS; do
  expect "$(has_env $v)" 0 "no $v by default"
done
C=(--set server.workerThreads=4 --set database.poolSize=20 --set database.minConnections=0 \
  --set database.idleTimeoutSeconds=120)
expect "$(env_val AXL_WORKER_THREADS "${C[@]}")" 4 "server.workerThreads"
expect "$(env_val AXL_DB_POOL_SIZE "${C[@]}")" 20 "database.poolSize"
expect "$(env_val AXL_DB_MIN_CONNECTIONS "${C[@]}")" 0 "database.minConnections=0 renders"
expect "$(env_val AXL_DB_IDLE_TIMEOUT_SECS "${C[@]}")" 120 "database.idleTimeoutSeconds"
expect "$(render -f "$CHART/ci/postgres-values.yaml" --set worker.enabled=true "${C[@]}" | \
  yq 'select(.kind == "Deployment" and (.metadata.name | test("-worker$"))) | .spec.template.spec.containers[0].env[] | select(.name == "AXL_DB_POOL_SIZE") | .value')" 20 \
  "worker pods get database.poolSize"
expect "$(has_env AXL_DB_POOL_SIZE --set database.poolSize=20 \
  --set 'extraEnv[0].name=AXL_DB_POOL_SIZE' --set 'extraEnv[0].value=5')" 1 "extraEnv AXL_DB_POOL_SIZE: exactly one entry"
render --set server.workerThreads=0 >/dev/null 2>&1 && fail "server.workerThreads=0 passes the schema"
render --set database.poolSize=lots >/dev/null 2>&1 && fail "a non-number database.poolSize passes the schema"

# extraEnv overrides chart-rendered env without duplicate entries
expect "$(has_env AXL_TRUSTED_PROXY_HEADER --set ingress.enabled=true \
  --set 'extraEnv[0].name=AXL_TRUSTED_PROXY_HEADER' --set 'extraEnv[0].value=X-Real-IP')" 1 \
  "extraEnv AXL_TRUSTED_PROXY_HEADER: exactly one entry"
expect "$(env_val AXL_TRUSTED_PROXY_HEADER --set ingress.enabled=true \
  --set 'extraEnv[0].name=AXL_TRUSTED_PROXY_HEADER' --set 'extraEnv[0].value=X-Real-IP')" X-Real-IP \
  "extraEnv AXL_TRUSTED_PROXY_HEADER wins"
expect "$(has_env AXL_PUBLIC_URL --set publicUrl=https://x.test \
  --set 'extraEnv[0].name=AXL_PUBLIC_URL' --set 'extraEnv[0].value=https://y.test')" 1 \
  "extraEnv AXL_PUBLIC_URL: exactly one entry"
expect "$(env_val AXL_PUBLIC_URL --set publicUrl=https://x.test \
  --set 'extraEnv[0].name=AXL_PUBLIC_URL' --set 'extraEnv[0].value=https://y.test')" https://y.test \
  "extraEnv AXL_PUBLIC_URL wins"

# invalid UI settings are rejected (schema or template)
rejects() { local why="$1"; shift; if helm template t "$CHART" -f "$S" "$@" >/dev/null 2>&1; then fail "$why was accepted"; fi; }
rejects "ui.auth.mode=open" --set ui.auth.mode=open
rejects "trustedHeader without a name" --set ui.auth.mode=trustedHeader
rejects "a bad trusted header name" "${TH[@]}" --set "ui.auth.trustedHeader.name=x user"
rejects "secret value and existingSecret" --set ui.auth.secret.value=sixteen-chars-xx --set ui.auth.secret.existingSecret=mine
rejects "a short secret value" --set ui.auth.secret.value=short
rejects "a trusted header name in secret mode" --set ui.auth.trustedHeader.name=X-User
rejects "an unknown ui key" --set ui.auth.secrets.value=x
rejects "the old adminSecret block" --set adminSecret.existingSecret=mine
has "$(helm template t "$CHART" -f "$S" --set ui.auth.secret.value=sixteen-chars-xx \
  --set ui.auth.secret.existingSecret=mine 2>&1 || true)" "set either value or existingSecret, not both" \
  || fail "combo error message"

# GitHub token: only from a named Secret, off by default
expect "$(has_env AXL_GITHUB_TOKEN)" 0 "no GitHub token by default"
expect "$(env_of --set github.tokenSecret.name=gh | yq '.[] | select(.name == "AXL_GITHUB_TOKEN") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  gh/token "GitHub token secret ref"
expect "$(env_of --set github.tokenSecret.name=gh --set github.tokenSecret.key=pat | yq '.[] | select(.name == "AXL_GITHUB_TOKEN") | .valueFrom.secretKeyRef.key')" \
  pat "GitHub token secret key"
rejects "an unknown github key" --set github.token=x

# GitHub merge token: only from a named Secret, off by default, apart from the read token
expect "$(has_env AXL_GITHUB_MERGE_TOKEN)" 0 "no GitHub merge token by default"
expect "$(env_of --set github.tokenSecret.name=gh | yq '[.[] | select(.name == "AXL_GITHUB_MERGE_TOKEN")] | length')" \
  0 "a read token alone mounts no merge token"
expect "$(env_of --set github.tokenSecret.name=gh --set github.mergeTokenSecret.name=gh-merge | yq '.[] | select(.name == "AXL_GITHUB_MERGE_TOKEN") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  gh-merge/token "GitHub merge token secret ref"
expect "$(env_of --set github.tokenSecret.name=gh --set github.mergeTokenSecret.name=gh --set github.mergeTokenSecret.key=merge | yq '.[] | select(.name == "AXL_GITHUB_MERGE_TOKEN") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  gh/merge "GitHub merge token secret key"
expect "$(env_of --set github.tokenSecret.name=gh --set github.mergeTokenSecret.name=gh --set github.mergeTokenSecret.key=merge | yq '.[] | select(.name == "AXL_GITHUB_TOKEN") | .valueFrom.secretKeyRef.key')" \
  token "the read token keeps its own key"
# github.webhookUrl: AXL_GITHUB_WEBHOOK_URL only when set
expect "$(has_env AXL_GITHUB_WEBHOOK_URL)" 0 "no AXL_GITHUB_WEBHOOK_URL by default"
expect "$(env_val AXL_GITHUB_WEBHOOK_URL --set github.webhookUrl=https://hooks.test/v1/forge/github/webhook)" \
  https://hooks.test/v1/forge/github/webhook "github.webhookUrl renders AXL_GITHUB_WEBHOOK_URL"
expect "$(has_env AXL_GITHUB_WEBHOOK_URL --set github.webhookUrl=https://hooks.test/x \
  --set 'extraEnv[0].name=AXL_GITHUB_WEBHOOK_URL' --set 'extraEnv[0].value=https://y.test/x')" 1 \
  "extraEnv AXL_GITHUB_WEBHOOK_URL: exactly one entry"
rejects "an unknown github value" --set github.webhookUri=x
rejects "an empty merge token key" --set github.mergeTokenSecret.name=gh --set github.mergeTokenSecret.key=
rejects "an unknown merge token key" --set github.mergeTokenSecret.value=x

# Delivery webhook key: only from a named Secret, off by default
expect "$(has_env AXL_SECRET_KEY)" 0 "no secret key by default"
expect "$(env_of --set secretKeySecret.name=axle-keys | yq '.[] | select(.name == "AXL_SECRET_KEY") | .valueFrom.secretKeyRef | .name + "/" + .key')" \
  axle-keys/secret-key "secret key secret ref"
expect "$(env_of --set secretKeySecret.name=axle-keys --set secretKeySecret.key=delivery | yq '.[] | select(.name == "AXL_SECRET_KEY") | .valueFrom.secretKeyRef.key')" \
  delivery "secret key secret key"
rejects "an empty secret key key" --set secretKeySecret.name=k --set secretKeySecret.key=
rejects "an inline secret key" --set secretKeySecret.value=x

# metrics: off by default; enabled adds the env, a container port and a separate ClusterIP
# Service; the main Service (which may be exposed) never carries the metrics port; the
# ServiceMonitor needs both flags and selects only the metrics Service; the ingress never
# routes to the metrics port
M="$CHART/ci/metrics-values.yaml"
svc() { local name="$1"; shift; render "$@" | yq "select(.kind == \"Service\" and .metadata.name == \"$name\")"; }
main_metrics_ports() { svc t-axle "$@" | yq '[.spec.ports[] | select(.name == "metrics" or .port == 9420)] | length'; }
expect "$(count ServiceMonitor -f "$S")" 0 "no ServiceMonitor by default"
expect "$(has_env AXL_METRICS_BIND)" 0 "no AXL_METRICS_BIND by default"
expect "$(count Service -f "$S")" 1 "no metrics Service by default"
expect "$(main_metrics_ports -f "$S")" 0 "no metrics port on the main Service by default"
expect "$(doc Deployment -f "$S" | yq '[.spec.template.spec.containers[0].ports[] | select(.name == "metrics")] | length')" 0 \
  "no metrics container port by default"
expect "$(env_val AXL_METRICS_BIND --set metrics.enabled=true)" 0.0.0.0:9420 "AXL_METRICS_BIND when enabled"
expect "$(env_val AXL_METRICS_BIND --set metrics.enabled=true --set metrics.port=9500)" 0.0.0.0:9500 "AXL_METRICS_BIND custom port"
expect "$(doc Deployment -f "$S" --set metrics.enabled=true | yq '.spec.template.spec.containers[0].ports[] | select(.name == "metrics") | .containerPort')" \
  9420 "metrics container port"
for type in ClusterIP LoadBalancer NodePort; do
  expect "$(main_metrics_ports -f "$S" --set metrics.enabled=true --set service.type=$type)" 0 \
    "no metrics port on the main $type Service"
  ms="$(svc t-axle-metrics -f "$S" --set metrics.enabled=true --set service.type=$type)"
  expect "$(echo "$ms" | yq '.spec.type')" ClusterIP "metrics Service is ClusterIP with service.type=$type"
  expect "$(echo "$ms" | yq '.spec.ports[] | select(.name == "metrics") | .port + "/" + .targetPort')" \
    9420/metrics "metrics Service port with service.type=$type"
  expect "$(echo "$ms" | yq '.spec.ports | length')" 1 "metrics Service has only the metrics port"
done
expect "$(svc t-axle-metrics -f "$S" --set metrics.enabled=true | yq '.metadata.labels."app.kubernetes.io/component"')" \
  metrics "metrics Service component label"
expect "$(svc t-axle-metrics -f "$S" --set metrics.enabled=true | yq '.spec.selector | to_entries | map(.key + "=" + .value) | sort | join(",")')" \
  "app.kubernetes.io/instance=t,app.kubernetes.io/name=axle" "metrics Service pod selector"
# a long fullname still gives a valid metrics Service name: at most 63 characters, no `--`
long="$(printf 'a%.0s' $(seq 54))-bbbbbbbb"   # 63 characters, a hyphen at position 55
expect "${#long}" 63 "long fullnameOverride length"
mname="$(render -f "$S" --set metrics.enabled=true --set fullnameOverride="$long" \
  | yq 'select(.kind == "Service" and .metadata.labels."app.kubernetes.io/component" == "metrics") | .metadata.name')"
[ "${#mname}" -le 63 ] || fail "metrics Service name too long: ${#mname} ($mname)"
[[ "$mname" == *-metrics ]] || fail "metrics Service name lacks -metrics: $mname"
[[ "$mname" != *--* ]] || fail "metrics Service name has --: $mname"
# the ServiceMonitor's matchLabels match exactly one Service: the metrics one
sel="$(doc ServiceMonitor -f "$M" | yq -o=json -I=0 '.spec.selector.matchLabels')"
matched="$(render -f "$M" --set service.type=LoadBalancer | SEL="$sel" yq 'select(.kind == "Service") | select((.metadata.labels // {}) as $l | (env(SEL) | to_entries | all_c($l[.key] == .value))) | .metadata.name' | grep -v '^---$' | paste -sd, -)"
expect "$matched" t-axle-metrics "ServiceMonitor selects only the metrics Service"
expect "$(count ServiceMonitor -f "$S" --set metrics.enabled=true)" 0 "no ServiceMonitor without serviceMonitor.enabled"
expect "$(has_env AXL_METRICS_BIND --set metrics.enabled=true \
  --set 'extraEnv[0].name=AXL_METRICS_BIND' --set 'extraEnv[0].value=0.0.0.0:9999')" 1 \
  "extraEnv AXL_METRICS_BIND: exactly one entry"
sm="$(doc ServiceMonitor -f "$M")"
expect "$(echo "$sm" | yq '.apiVersion')" monitoring.coreos.com/v1 "ServiceMonitor apiVersion"
expect "$(echo "$sm" | yq '.spec.endpoints[0].port')" metrics "ServiceMonitor port"
expect "$(echo "$sm" | yq '.spec.endpoints[0].path')" /metrics "ServiceMonitor path"
expect "$(echo "$sm" | yq '.spec.endpoints[0].interval')" 15s "ServiceMonitor interval"
expect "$(echo "$sm" | yq '.spec.endpoints[0].scrapeTimeout')" 10s "ServiceMonitor scrapeTimeout"
expect "$(echo "$sm" | yq '.metadata.labels.release')" kube-prometheus-stack "ServiceMonitor extra label"
expect "$(echo "$sm" | yq '.spec.selector.matchLabels."app.kubernetes.io/name"')" axle "ServiceMonitor selector"
expect "$(doc ServiceMonitor -f "$M" --set metrics.serviceMonitor.scrapeTimeout= | yq '.spec.endpoints[0] | has("scrapeTimeout")')" \
  false "no scrapeTimeout when unset"
expect "$(doc ServiceMonitor -f "$S" --set metrics.enabled=true --set metrics.serviceMonitor.enabled=true | yq '.spec.endpoints[0].interval')" \
  30s "ServiceMonitor default interval"
ing="$(doc Ingress -f "$M" --set ingress.enabled=true --set 'ingress.hosts[0].host=axle.example.com')"
expect "$(echo "$ing" | yq '[.spec.rules[].http.paths[].backend.service.port.name] | unique | join(",")')" http \
  "ingress routes only to http with metrics on"
rejects "serviceMonitor without metrics" --set metrics.serviceMonitor.enabled=true
has "$(helm template t "$CHART" -f "$S" --set metrics.serviceMonitor.enabled=true 2>&1 || true)" \
  "metrics.serviceMonitor.enabled needs metrics.enabled=true" || fail "serviceMonitor error message"
rejects "metrics on the main port" --set metrics.enabled=true --set metrics.port=7420
rejects "an unknown metrics key" --set metrics.bind=x

# ServiceMonitor namespace and namespaceSelector: the release namespace by default, both
# overridable
expect "$(doc ServiceMonitor -f "$M" -n axle | yq '.metadata.namespace')" axle "ServiceMonitor in the release namespace"
expect "$(doc ServiceMonitor -f "$M" -n axle | yq '.spec.namespaceSelector.matchNames | join(",")')" axle \
  "ServiceMonitor selects the release namespace"
expect "$(doc ServiceMonitor -f "$M" -n axle --set metrics.serviceMonitor.namespace=monitoring | yq '.metadata.namespace')" \
  monitoring "ServiceMonitor namespace override"
expect "$(doc ServiceMonitor -f "$M" -n axle --set metrics.serviceMonitor.namespace=monitoring | yq '.spec.namespaceSelector.matchNames | join(",")')" \
  axle "ServiceMonitor in another namespace still selects the release namespace"
expect "$(doc ServiceMonitor -f "$M" --set metrics.serviceMonitor.namespaceSelector.any=true | yq -o=json -I=0 '.spec.namespaceSelector')" \
  '{"any":true}' "ServiceMonitor namespaceSelector override"

# PrometheusRule: off by default and with metrics alone; needs metrics.enabled; every alert
# on by default with its thresholds, scoped to this release's series, with annotations and a
# runbook link; every threshold, window, duration and severity overridable; alerts can be
# turned off one by one; extra labels and rules
expect "$(count PrometheusRule -f "$S")" 0 "no PrometheusRule by default"
expect "$(count PrometheusRule -f "$S" --set metrics.enabled=true)" 0 "no PrometheusRule with metrics alone"
expect "$(count PrometheusRule -f "$S" --set metrics.enabled=true --set metrics.prometheusRule.enabled=true)" 1 \
  "PrometheusRule with metrics.prometheusRule.enabled"
expect "$(count ServiceMonitor -f "$S" --set metrics.enabled=true --set metrics.prometheusRule.enabled=true)" 0 \
  "PrometheusRule does not need the ServiceMonitor"
rejects "prometheusRule without metrics" --set metrics.prometheusRule.enabled=true
has "$(helm template t "$CHART" -f "$S" --set metrics.prometheusRule.enabled=true 2>&1 || true)" \
  "metrics.prometheusRule.enabled needs metrics.enabled=true" || fail "prometheusRule error message"
pr="$(doc PrometheusRule -f "$M" -n axle)"
expect "$(echo "$pr" | yq '.apiVersion')" monitoring.coreos.com/v1 "PrometheusRule apiVersion"
expect "$(echo "$pr" | yq '.metadata.namespace')" axle "PrometheusRule in the release namespace"
expect "$(echo "$pr" | yq '.metadata.labels.release')" kube-prometheus-stack "PrometheusRule extra label"
expect "$(echo "$pr" | yq '[.spec.groups[0].rules[].alert] | join(",")')" \
  AxleSlowRoute,AxleDbPoolSaturated,AxleBackgroundJobFailing,AxleOutboxRelayFailing,AxleDown "PrometheusRule alerts"
rule() { local alert="$1"; shift; doc PrometheusRule -f "$M" -n axle "$@" | yq ".spec.groups[0].rules[] | select(.alert == \"$alert\")"; }
for alert in AxleSlowRoute AxleDbPoolSaturated AxleBackgroundJobFailing AxleOutboxRelayFailing AxleDown; do
  r="$(echo "$pr" | yq ".spec.groups[0].rules[] | select(.alert == \"$alert\")")"
  has "$(echo "$r" | yq '.expr')" 'job="t-axle-metrics",namespace="axle"' || fail "$alert is scoped to the release"
  [ -n "$(echo "$r" | yq '.annotations.summary // ""')" ] || fail "$alert summary"
  [ -n "$(echo "$r" | yq '.annotations.description // ""')" ] || fail "$alert description"
  lower="$(echo "$alert" | tr '[:upper:]' '[:lower:]')"
  expect "$(echo "$r" | yq '.annotations.runbook_url')" \
    "https://github.com/ReyemTech/axle/blob/main/docs/monitoring.md#$lower" "$alert runbook_url"
  grep -qx "### $alert" docs/monitoring.md || fail "docs/monitoring.md has no '### $alert' runbook"
done
expect "$(rule AxleSlowRoute | yq '.expr')" \
  'histogram_quantile(0.95, sum by (namespace, route, le) (rate(axl_http_request_seconds_bucket{job="t-axle-metrics",namespace="axle",route=~"/ui.*|/v1/.*",route!~"/ui/live|/v1/events|/v1/admin/(backup|export|import)|/mcp.*"}[5m]))) > 1.5' \
  "AxleSlowRoute expr"
expect "$(rule AxleSlowRoute | yq '.for + "/" + .labels.severity')" 10m/warning "AxleSlowRoute for and severity"
expect "$(rule AxleDbPoolSaturated | yq '.expr')" \
  'histogram_quantile(0.95, sum by (namespace, pod, instance, le) (rate(axl_db_pool_acquire_seconds_bucket{job="t-axle-metrics",namespace="axle"}[5m]))) > 0.25' \
  "AxleDbPoolSaturated expr"
expect "$(rule AxleDbPoolSaturated | yq '.for + "/" + .labels.severity')" 10m/warning "AxleDbPoolSaturated for and severity"
expect "$(rule AxleBackgroundJobFailing | yq '.expr')" \
  'sum by (namespace, loop) (increase(axl_tick_errors_total{job="t-axle-metrics",namespace="axle",loop!~"outbox_relay"}[15m])) > 0' \
  "AxleBackgroundJobFailing expr"
expect "$(rule AxleBackgroundJobFailing | yq '.for + "/" + .labels.severity')" 15m/warning "AxleBackgroundJobFailing for and severity"
expect "$(rule AxleOutboxRelayFailing | yq '.expr')" \
  'sum by (namespace, pod, instance) (increase(axl_tick_errors_total{job="t-axle-metrics",namespace="axle",loop="outbox_relay"}[5m])) > 0' \
  "AxleOutboxRelayFailing expr"
expect "$(rule AxleOutboxRelayFailing | yq '.for + "/" + .labels.severity')" 5m/critical "AxleOutboxRelayFailing for and severity"
expect "$(rule AxleDown | yq '.expr')" \
  'up{job="t-axle-metrics",namespace="axle"} == 0 or absent(up{job="t-axle-metrics",namespace="axle"})' "AxleDown expr"
expect "$(rule AxleDown | yq '.for + "/" + .labels.severity')" 5m/critical "AxleDown for and severity"
# overrides
P=metrics.prometheusRule
o="$(rule AxleSlowRoute --set $P.rules.slowRoute.threshold=5 --set $P.rules.slowRoute.window=10m \
  --set $P.rules.slowRoute.for=30m --set $P.rules.slowRoute.severity=critical \
  --set $P.rules.slowRoute.routes='/ui.*' --set $P.rules.slowRoute.excludeRoutes=)"
expect "$(echo "$o" | yq '.expr')" \
  'histogram_quantile(0.95, sum by (namespace, route, le) (rate(axl_http_request_seconds_bucket{job="t-axle-metrics",namespace="axle",route=~"/ui.*"}[10m]))) > 5' \
  "AxleSlowRoute overrides"
expect "$(echo "$o" | yq '.for + "/" + .labels.severity')" 30m/critical "AxleSlowRoute for and severity overrides"
has "$(echo "$o" | yq '.annotations.summary')" "above 5s" || fail "AxleSlowRoute summary names the threshold"
o="$(rule AxleDbPoolSaturated --set $P.rules.dbPoolSaturated.threshold=0.5 --set $P.rules.dbPoolSaturated.for=20m \
  --set $P.rules.dbPoolSaturated.severity=critical)"
has "$(echo "$o" | yq '.expr')" ' > 0.5' || fail "AxleDbPoolSaturated threshold override"
expect "$(echo "$o" | yq '.for + "/" + .labels.severity')" 20m/critical "AxleDbPoolSaturated overrides"
o="$(rule AxleBackgroundJobFailing --set $P.rules.backgroundJobFailing.window=30m \
  --set $P.rules.backgroundJobFailing.for=1h --set $P.rules.backgroundJobFailing.excludeLoops=)"
expect "$(echo "$o" | yq '.expr')" \
  'sum by (namespace, loop) (increase(axl_tick_errors_total{job="t-axle-metrics",namespace="axle"}[30m])) > 0' \
  "AxleBackgroundJobFailing overrides"
expect "$(echo "$o" | yq '.for')" 1h "AxleBackgroundJobFailing for override"
expect "$(rule AxleOutboxRelayFailing --set $P.rules.outboxRelayFailing.severity=warning | yq '.labels.severity')" \
  warning "AxleOutboxRelayFailing severity override"
expect "$(rule AxleDown --set $P.rules.down.for=1m | yq '.for')" 1m "AxleDown for override"
expect "$(rule AxleDown --set $P.selector='job="axle"' | yq '.expr')" 'up{job="axle"} == 0 or absent(up{job="axle"})' \
  "selector override"
expect "$(rule AxleDown --set $P.runbookBaseUrl=https://wiki.example.com/axle/ | yq '.annotations.runbook_url')" \
  https://wiki.example.com/axle#axledown "runbookBaseUrl override"
expect "$(rule AxleDown --set $P.alertLabels.team=platform | yq '.labels.team + "/" + .labels.severity')" \
  platform/critical "alertLabels on every alert"
expect "$(doc PrometheusRule -f "$M" --set $P.rules.slowRoute.enabled=false --set $P.rules.down.enabled=false \
  | yq '[.spec.groups[0].rules[].alert] | join(",")')" AxleDbPoolSaturated,AxleBackgroundJobFailing,AxleOutboxRelayFailing \
  "alerts turned off one by one"
all_off="--set $P.rules.slowRoute.enabled=false --set $P.rules.dbPoolSaturated.enabled=false
  --set $P.rules.backgroundJobFailing.enabled=false --set $P.rules.outboxRelayFailing.enabled=false
  --set $P.rules.down.enabled=false"
# shellcheck disable=SC2086
expect "$(count PrometheusRule -f "$M" $all_off)" 0 "no PrometheusRule with every alert off"
# shellcheck disable=SC2086
expect "$(doc PrometheusRule -f "$M" $all_off --set "$P.additionalRules[0].alert=Extra" --set "$P.additionalRules[0].expr=vector(1)" \
  | yq '[.spec.groups[0].rules[].alert] | join(",")')" Extra "only additionalRules with every alert off"
expect "$(doc PrometheusRule -f "$M" --set "$P.additionalRules[0].alert=Extra" --set "$P.additionalRules[0].expr=vector(1)" \
  | yq '.spec.groups[0].rules[-1].alert')" Extra "additionalRules appended"
expect "$(doc PrometheusRule -f "$M" -n axle --set $P.namespace=monitoring | yq '.metadata.namespace')" monitoring \
  "PrometheusRule namespace override"
rejects "an unknown prometheusRule key" --set metrics.enabled=true --set $P.bogus=x
rejects "an unknown alert" --set metrics.enabled=true --set $P.rules.bogus.enabled=true
rejects "a non-numeric threshold" --set metrics.enabled=true --set-string $P.rules.slowRoute.threshold=fast
rejects "a bad duration" --set metrics.enabled=true --set $P.rules.down.for=soon

# ingress is off by default and renders when enabled
expect "$(count Ingress -f "$CHART/ci/sqlite-values.yaml")" 0 "ingress off by default"
expect "$(count Ingress -f "$CHART/ci/sqlite-values.yaml" --set ingress.enabled=true --set 'ingress.hosts[0].host=axle.example.com')" 1 "ingress on"

# ingress-nginx (or no class): SSE annotations by default, a value set in ingress.annotations wins
ING=(-f "$CHART/ci/sqlite-values.yaml" --set ingress.enabled=true --set 'ingress.hosts[0].host=axle.example.com')
ann() { doc Ingress "${ING[@]}" "$@" | yq '.metadata.annotations'; }
for cls in "" nginx; do
  a="$(ann --set "ingress.className=$cls")"
  expect "$(echo "$a" | yq '."nginx.ingress.kubernetes.io/proxy-buffering"')" off "ingress '$cls' proxy-buffering"
  expect "$(echo "$a" | yq '."nginx.ingress.kubernetes.io/proxy-read-timeout"')" 3600 "ingress '$cls' proxy-read-timeout"
  expect "$(echo "$a" | yq '."nginx.ingress.kubernetes.io/proxy-send-timeout"')" 3600 "ingress '$cls' proxy-send-timeout"
done
a="$(ann --set ingress.className=nginx --set-string 'ingress.annotations.nginx\.ingress\.kubernetes\.io/proxy-read-timeout=7200' \
  --set 'ingress.annotations.extra=x')"
expect "$(echo "$a" | yq '."nginx.ingress.kubernetes.io/proxy-read-timeout"')" 7200 "ingress annotation override"
expect "$(echo "$a" | yq '.extra')" x "ingress extra annotation kept"
expect "$(ann --set ingress.className=traefik)" null "no nginx annotations for another class"

# schema: replicas > 1 only with postgres, database mode must be known, postgres needs a secret
if helm template t "$CHART" --set replicaCount=2 >/dev/null 2>&1; then fail "replicaCount=2 was accepted with sqlite"; fi
if render -f "$CHART/ci/sqlite-values.yaml" --set replicaCount=3 >/dev/null 2>&1; then fail "sqlite with 3 replicas rendered"; fi
if helm template t "$CHART" --set replicaCount=0 >/dev/null 2>&1; then fail "replicaCount=0 was accepted"; fi
# the template refuses it too, should schema validation be skipped
out="$(render -f "$CHART/ci/sqlite-values.yaml" --set replicaCount=3 --skip-schema-validation 2>&1)" \
  && fail "sqlite with 3 replicas rendered without the schema"
has "$out" "replicaCount > 1 needs database.mode=postgres" || fail "sqlite replicas message: $out"
if helm template t "$CHART" --set database.mode=mysql >/dev/null 2>&1; then fail "database.mode=mysql was accepted"; fi
if helm template t "$CHART" --set database.mode=postgres >/dev/null 2>&1; then fail "postgres without existingSecret was accepted"; fi

# worker.enabled (Postgres only): a web Deployment (AXL_ROLE=web, behind the Service, with the
# migrate init container) and a worker Deployment (AXL_ROLE=worker, no Service, its own
# replicas, resources, probes and PDB); off, the chart renders exactly what it did before.
P="$CHART/ci/postgres-values.yaml"
expect "$(render -f "$P" --set worker.enabled=false)" "$(render -f "$P")" "worker.enabled=false renders the same"
S=(-f "$CHART/ci/sqlite-values.yaml" --set ui.auth.secret.value=fixed-secret-0123456789)
expect "$(render "${S[@]}" --set autoscaling.enabled=false --set worker.enabled=false)" "$(render "${S[@]}")" \
  "sqlite renders the same with the worker and autoscaling off"
expect "$(count Deployment -f "$P")" 1 "one Deployment without the worker"
expect "$(doc Deployment -f "$P" | yq '.spec.template.spec.containers[0].env[] | select(.name == "AXL_ROLE")')" "" \
  "no AXL_ROLE without the worker"
W=(-f "$P" --set worker.enabled=true --set replicaCount=2 --set worker.replicaCount=2 \
  --set worker.resources.limits.memory=128Mi --set resources.limits.memory=512Mi \
  --set worker.probes.readiness.periodSeconds=9 --set metrics.enabled=true)
dep() { render "${W[@]}" "${@:2}" | yq "select(.kind == \"Deployment\" and .metadata.name == \"$1\")"; }
expect "$(count Deployment "${W[@]}")" 2 "two Deployments with the worker"
web="$(dep t-axle)"; wrk="$(dep t-axle-worker)"
envof() { echo "$1" | yq ".spec.template.spec.containers[0].env[] | select(.name == \"$2\") | .value"; }
expect "$(envof "$web" AXL_ROLE)" web "web role"
expect "$(envof "$wrk" AXL_ROLE)" worker "worker role"
expect "$(envof "$wrk" AXL_FINDINGS_EMBEDDINGS_PROVIDER)" openai "worker embeddings provider"
expect "$(envof "$wrk" AXL_FINDINGS_EMBEDDINGS_ENDPOINT)" http://t-axle-embeddings.default.svc:8080 "worker embeddings endpoint"
expect "$(envof "$wrk" AXL_FINDINGS_EMBEDDINGS_MODEL)" BAAI/bge-small-en-v1.5 "worker embeddings model"
for name in PROVIDER ENDPOINT MODEL; do
  expect "$(envof "$wrk" AXL_KNOWLEDGE_EMBEDDINGS_$name)" "$(envof "$wrk" AXL_FINDINGS_EMBEDDINGS_$name)" "worker sets both embeddings $name names"
done
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].args | join(" ")')" "serve --role worker --bind 0.0.0.0:7420" "worker args"
expect "$(echo "$web" | yq '.spec.replicas')" 2 "web replicas"
expect "$(echo "$wrk" | yq '.spec.replicas')" 2 "worker replicas"
expect "$(echo "$web" | yq '.spec.template.spec.initContainers | length')" 1 "web runs the migrate init container"
expect "$(echo "$wrk" | yq '.spec.template.spec.initContainers')" null "worker has no init container"
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].resources.limits.memory')" 128Mi "worker resources"
expect "$(echo "$web" | yq '.spec.template.spec.containers[0].resources.limits.memory')" 512Mi "web resources"
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].readinessProbe.periodSeconds')" 9 "worker readiness override"
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].livenessProbe.periodSeconds')" 10 "worker liveness default"
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].readinessProbe.httpGet.path')" /readyz "worker readiness path"
expect "$(echo "$wrk" | yq '.spec.template.spec.containers[0].ports[].name' | tr '\n' ' ')" "probes metrics " "worker ports"
# selects SELECTOR LABELS: whether a selector (JSON) matches pod labels (JSON) exactly.
selects() { yq -n "($2) as \$l | ($1) | to_entries | map(.value == \$l[.key]) | all"; }
# Only the worker metrics Service selects worker pods; every other Service selects web pods.
wl="$(echo "$wrk" | yq -o=json -I=0 '.spec.template.metadata.labels')"
webl="$(echo "$web" | yq -o=json -I=0 '.spec.template.metadata.labels')"
for svc in $(render "${W[@]}" | yq -N 'select(.kind == "Service" and '"$axle_only"') | .metadata.name'); do
  sel="$(render "${W[@]}" | yq -N -o=json -I=0 "select(.kind == \"Service\" and .metadata.name == \"$svc\") | .spec.selector")"
  if [ "$svc" = t-axle-worker-metrics ]; then
    expect "$(selects "$sel" "$wl")" true "$svc selects worker pods"
    expect "$(selects "$sel" "$webl")" false "$svc does not select web pods"
  else
    expect "$(selects "$sel" "$wl")" false "$svc does not select worker pods"
    expect "$(selects "$sel" "$webl")" true "$svc selects web pods"
  fi
done
expect "$(selects "$(echo "$web" | yq -o=json -I=0 '.spec.selector.matchLabels')" "$wl")" false \
  "the web selector does not match worker pods"
pdbs="$(render "${W[@]}" | yq -N 'select(.kind == "PodDisruptionBudget") | .metadata.name' | tr '\n' ' ')"
expect "$pdbs" "t-axle t-axle-worker " "a PDB per Deployment with 2 replicas each"
expect "$(render "${W[@]}" --set worker.replicaCount=1 | yq -N 'select(.kind == "PodDisruptionBudget") | .metadata.name' | tr '\n' ' ')" \
  "t-axle " "no worker PDB with one worker"
expect "$(count ServiceMonitor "${W[@]}" --set metrics.serviceMonitor.enabled=true)" 2 "a ServiceMonitor per Deployment"
# autoscaling: an HPA on the web Deployment only, which then renders no replicas
expect "$(count HorizontalPodAutoscaler "${W[@]}")" 0 "no HPA by default"
HPA=(--set autoscaling.enabled=true --set resources.requests.cpu=250m)
hpa="$(doc HorizontalPodAutoscaler "${W[@]}" "${HPA[@]}" --set autoscaling.minReplicas=3)"
expect "$(echo "$hpa" | yq '.spec.scaleTargetRef.name')" t-axle "HPA targets the web Deployment"
expect "$(echo "$hpa" | yq '.spec.minReplicas')" 3 "HPA minReplicas"
expect "$(dep t-axle "${HPA[@]}" | yq '.spec | has("replicas")')" false "web replicas left to the HPA"
expect "$(dep t-axle-worker "${HPA[@]}" | yq '.spec.replicas')" 2 "worker replicas kept"
expect "$(dep t-axle "${HPA[@]}" | yq '.spec.template.spec.containers[0].resources.requests.cpu')" 250m "web CPU request"
# The CPU autoscaler needs a CPU request to scale on (schema and template).
if render "${W[@]}" --set autoscaling.enabled=true >/dev/null 2>&1; then fail "autoscaling without a CPU request rendered"; fi
out="$(render "${W[@]}" --set autoscaling.enabled=true --skip-schema-validation 2>&1)" \
  && fail "autoscaling without a CPU request rendered without the schema"
has "$out" "autoscaling.enabled needs a positive resources.requests.cpu" || fail "CPU request message: $out"
# A zero or negative request, in any spelling, is refused by the template (the schema leaves
# quantities to Kubernetes); every positive quantity renders.
for bad in -0 -0m 0n 0u 0Ki +0 0e3 .0 000m 0 0m 0.0 -1 " 0 " "-1m" "+-1"; do
  out="$(render "${W[@]}" --set autoscaling.enabled=true --set-string "resources.requests.cpu=$bad" 2>&1)" \
    && fail "autoscaling with cpu=\"$bad\" rendered"
  has "$out" "needs a positive resources.requests.cpu" || fail "CPU message ($bad): $out"
done
for bad in 0 0.0 -1 -0.5; do
  if render "${W[@]}" --set autoscaling.enabled=true --set "resources.requests.cpu=$bad" >/dev/null 2>&1; then
    fail "autoscaling with cpu=$bad (a number) rendered"
  fi
done
for good in 1 0.5 250m 1.5 100 1e3 100n 1Ki; do
  render "${W[@]}" --set autoscaling.enabled=true --set "resources.requests.cpu=$good" >/dev/null \
    || fail "autoscaling with cpu=$good refused"
done
for good in 1 0.5 250m 5e-1 +1 1e3 100n 1Ki 500m 0.001 2.5Gi; do
  render "${W[@]}" --set autoscaling.enabled=true --set-string "resources.requests.cpu=$good" >/dev/null \
    || fail "autoscaling with cpu=\"$good\" refused"
done
# With the autoscaler off, nothing reads the request: null requests render.
render -f "$P" --set resources.requests=null >/dev/null || fail "resources.requests=null refused with autoscaling off"
render -f "$P" --set worker.enabled=true --set resources.requests=null >/dev/null \
  || fail "resources.requests=null refused with the worker and autoscaling off"
# refused: the worker with SQLite (schema and template), autoscaling without the worker,
# AXL_ROLE in extraEnv with the worker
if render -f "$CHART/ci/sqlite-values.yaml" --set worker.enabled=true >/dev/null 2>&1; then fail "sqlite with a worker rendered"; fi
out="$(render -f "$CHART/ci/sqlite-values.yaml" --set worker.enabled=true --skip-schema-validation 2>&1)" \
  && fail "sqlite with a worker rendered without the schema"
has "$out" "worker.enabled needs database.mode=postgres" || fail "sqlite worker message: $out"
if render -f "$P" "${HPA[@]}" >/dev/null 2>&1; then fail "autoscaling without the worker rendered"; fi
out="$(render -f "$P" "${HPA[@]}" --skip-schema-validation 2>&1)" \
  && fail "autoscaling without the worker rendered without the schema"
has "$out" "autoscaling.enabled needs worker.enabled" || fail "autoscaling message: $out"
out="$(render -f "$P" --set worker.enabled=true --set 'extraEnv[0].name=AXL_ROLE' --set 'extraEnv[0].value=all' 2>&1)" \
  && fail "AXL_ROLE in extraEnv rendered with the worker"
has "$out" "extraEnv must not set AXL_ROLE" || fail "extraEnv role message: $out"

# embeddings (on by default): TEI as <fullname>-embeddings, a Deployment and a Service on 8080
# with its own labels, no Axle object selecting it; Axle pods receive endpoint defaults.
tei() { render -f "$P" "${@:2}" | yq "select(.kind == \"$1\" and .metadata.name == \"t-axle-embeddings\")"; }
emb() { render -f "$P" "$@" | yq -N 'select((.metadata.labels."app.kubernetes.io/component" // "") == "embeddings") | .kind' | paste -sd, -; }
notes() { helm install t "$CHART" --dry-run=client -n axle -f "$P" "$@" | sed -n '/^NOTES:/,$p'; }
expect "$(emb)" "Service,Deployment" "embeddings render a Deployment and a Service by default"
d="$(tei Deployment)"; c='.spec.template.spec.containers[0]'
expect "$(echo "$d" | yq "$c.image")" ghcr.io/huggingface/text-embeddings-inference:cpu-1.10.1 "TEI image is pinned"
expect "$(echo "$d" | yq "$c.env[] | select(.name == \"MODEL_ID\") | .value")" BAAI/bge-small-en-v1.5 "TEI model"
expect "$(echo "$d" | yq "$c.env[] | select(.name == \"PORT\") | .value")" 8080 "TEI port env"
expect "$(echo "$d" | yq "$c.ports[0].containerPort")" 8080 "TEI container port"
for p in startupProbe livenessProbe readinessProbe; do
  expect "$(echo "$d" | yq "$c.$p.httpGet.path")" /health "TEI $p path"
done
expect "$(echo "$d" | yq "$c.startupProbe.failureThreshold")" 60 "TEI startup failureThreshold"
expect "$(echo "$d" | yq "$c.securityContext.readOnlyRootFilesystem")" true "TEI readOnlyRootFilesystem"
expect "$(echo "$d" | yq '.spec.template.spec.securityContext.runAsNonRoot')" true "TEI runAsNonRoot"
expect "$(echo "$d" | yq "$c.resources.requests.memory")" 512Mi "TEI resources"
expect "$(echo "$d" | yq '.spec.template.spec.nodeSelector | to_json(0)')" '{"kubernetes.io/arch":"amd64"}' \
  "TEI runs on amd64 nodes, not Axle's nodeSelector"
expect "$(tei Deployment --set nodeSelector.pool=arm | yq '.spec.template.spec.nodeSelector.pool')" null \
  "Axle's nodeSelector does not apply to TEI"
expect "$(echo "$d" | yq '.spec.template.spec.volumes[] | select(.name == "cache") | has("emptyDir")')" true "TEI cache is an emptyDir by default"
expect "$(echo "$d" | yq '.spec.strategy')" null "TEI rolls without persistence"
expect "$(tei Service | yq '.spec.ports[0].port')" 8080 "TEI Service port"
expect "$(tei Service | yq '.spec.selector | to_json(0)')" "$(echo "$d" | yq '.spec.selector.matchLabels | to_json(0)')" \
  "TEI Service selects the TEI pods"
teil="$(echo "$d" | yq -o=json -I=0 '.spec.template.metadata.labels')"
axl="$(doc Deployment -f "$P" | yq -o=json -I=0 '.spec.template.metadata.labels')"
expect "$(selects "$(doc Service -f "$P" | yq -o=json -I=0 '.spec.selector')" "$teil")" false "the Axle Service does not select TEI pods"
expect "$(selects "$(tei Service | yq -o=json -I=0 '.spec.selector')" "$axl")" false "the TEI Service does not select Axle pods"
n="$(notes)"
axle_dep="$(doc Deployment -f "$P")"
expect "$(echo "$axle_dep" | yq "$c.env[] | select(.name == \"AXL_FINDINGS_EMBEDDINGS_PROVIDER\") | .value")" openai "Axle defaults embeddings provider to TEI"
expect "$(echo "$axle_dep" | yq "$c.env[] | select(.name == \"AXL_FINDINGS_EMBEDDINGS_ENDPOINT\") | .value")" http://t-axle-embeddings.default.svc:8080 "Axle defaults embeddings endpoint to TEI"
expect "$(echo "$axle_dep" | yq "$c.env[] | select(.name == \"AXL_FINDINGS_EMBEDDINGS_MODEL\") | .value")" BAAI/bge-small-en-v1.5 "Axle defaults embeddings model to TEI"
for name in PROVIDER ENDPOINT MODEL; do
  expect "$(echo "$axle_dep" | yq "$c.env[] | select(.name == \"AXL_KNOWLEDGE_EMBEDDINGS_$name\") | .value")" \
    "$(echo "$axle_dep" | yq "$c.env[] | select(.name == \"AXL_FINDINGS_EMBEDDINGS_$name\") | .value")" "Axle sets both embeddings $name names"
done
! has "$n" "embeddings_" || fail "notes no longer require embeddings setup"
# persistence: a PVC for the model cache, Recreate
d="$(tei Deployment --set embeddings.persistence.enabled=true --set embeddings.persistence.storageClass=fast)"
expect "$(echo "$d" | yq '.spec.strategy.type')" Recreate "TEI with a cache PVC recreates"
expect "$(echo "$d" | yq '.spec.template.spec.volumes[] | select(.name == "cache") | .persistentVolumeClaim.claimName')" \
  t-axle-embeddings-cache "TEI mounts its cache PVC"
pvc="$(render -f "$P" --set embeddings.persistence.enabled=true --set embeddings.persistence.storageClass=fast \
  | yq 'select(.kind == "PersistentVolumeClaim" and .metadata.name == "t-axle-embeddings-cache")')"
expect "$(echo "$pvc" | yq '.spec.resources.requests.storage + "/" + .spec.storageClassName')" 2Gi/fast "TEI cache PVC"
# disabled: no TEI or Axle embeddings defaults; no setup notes.
expect "$(emb --set embeddings.enabled=false)" "" "embeddings.enabled=false renders no TEI objects"
expect "$(doc Deployment -f "$P" --set embeddings.enabled=false | yq '.spec.template.spec.containers[0].env[] | select(.name | test("^AXL_(FINDINGS|KNOWLEDGE)_EMBEDDINGS_"))')" "" \
  "embeddings.enabled=false leaves the Axle embeddings defaults unset"
has "$(notes --set embeddings.enabled=false)" "embeddings_" && fail "notes mention embeddings while disabled"
# externalEndpoint: no TEI; Axle receives the external endpoint without a setup note.
expect "$(emb --set embeddings.externalEndpoint=http://tei.ml:8080)" "" "an external endpoint renders no TEI objects"
expect "$(doc Deployment -f "$P" --set embeddings.externalEndpoint=http://tei.ml:8080 | yq "$c.env[] | select(.name == \"AXL_FINDINGS_EMBEDDINGS_ENDPOINT\") | .value")" \
  http://tei.ml:8080 "Axle uses the external embeddings endpoint"
! has "$(notes --set embeddings.externalEndpoint=http://tei.ml:8080)" "embeddings_" || fail "notes do not require embeddings setup"

# fleetNode (off by default): an `axl node run` Deployment from the axle-runner image, its
# ServiceAccount, a Role and RoleBinding in the runs namespace and the run pods' NetworkPolicy.
F="$CHART/ci/fleet-node-values.yaml"
fleet() { render -f "$F" -n axle "${@:2}" | yq "select(.kind == \"$1\" and (.metadata.labels.\"app.kubernetes.io/component\" // \"\") == \"fleet-node\")"; }
fleet_kinds() { render "$@" | yq -N 'select((.metadata.labels."app.kubernetes.io/component" // "") == "fleet-node") | .kind' | paste -sd, -; }
expect "$(fleet_kinds -f "$P")" "" "fleetNode renders nothing by default"
expect "$(fleet_kinds -f "$P" --set fleetNode.existingSecret=x)" "" "fleetNode renders nothing while disabled"
expect "$(fleet_kinds -f "$F")" "NetworkPolicy,ServiceAccount,Role,RoleBinding,Deployment" "fleetNode objects"
d="$(fleet Deployment)"; c='.spec.template.spec.containers[0]'
expect "$(echo "$d" | yq "$c.image")" ghcr.io/reyemtech/axle-runner:"$(yq .appVersion "$CHART/Chart.yaml")" \
  "fleet node image defaults to the appVersion"
expect "$(fleet Deployment --set fleetNode.image.tag=1.2.3 | yq "$c.image")" ghcr.io/reyemtech/axle-runner:1.2.3 "fleet node image tag"
expect "$(echo "$d" | yq "$c.command | join(\" \")")" "axl node run" "fleet node runs axl node run"
expect "$(echo "$d" | yq '.spec.replicas')" 1 "one fleet node pod"
expect "$(echo "$d" | yq '.spec.strategy.type')" Recreate "fleet node never surges"
expect "$(echo "$d" | yq '.spec.template.spec.serviceAccountName')" t-axle-fleet-node "fleet node ServiceAccount"
expect "$(echo "$d" | yq '.spec.template.spec.securityContext.runAsNonRoot')" true "fleet node runAsNonRoot"
expect "$(echo "$d" | yq '.spec.template.spec.securityContext.runAsUser')" 10001 "fleet node uid"
expect "$(echo "$d" | yq '.spec.template.spec.securityContext.seccompProfile.type')" RuntimeDefault "fleet node seccomp"
expect "$(echo "$d" | yq "$c.securityContext.readOnlyRootFilesystem")" true "fleet node readOnlyRootFilesystem"
expect "$(echo "$d" | yq "$c.securityContext.allowPrivilegeEscalation")" false "fleet node no privilege escalation"
expect "$(echo "$d" | yq "$c.securityContext.capabilities.drop | join(\",\")")" ALL "fleet node drops all capabilities"
expect "$(echo "$d" | yq "$c.resources.requests.memory")" 128Mi "fleet node resources render"
expect "$(fleet Deployment --set fleetNode.resources.limits.memory=1Gi | yq "$c.resources.limits.memory")" 1Gi "fleet node resources are values"
expect "$(echo "$d" | yq '.spec.template.spec.volumes[] | select(.name == "node") | .secret.secretName')" axle-node "fleet node Secret"
expect "$(echo "$d" | yq "$c.volumeMounts[] | select(.name == \"node\") | .mountPath" | paste -sd, -)" \
  /home/axl/.axl/node.toml,/home/axl/.axl/node-token "fleet node mounts node.toml and node-token"
role="$(fleet Role)"
expect "$(echo "$role" | yq '.metadata.namespace')" axl-runs "Role in the runs namespace"
expect "$(echo "$role" | yq -o=json -I=0 '[.rules[] | {"r": .resources, "v": .verbs, "g": .apiGroups}]')" \
  '[{"r":["pods"],"v":["create","get","list","watch","delete"],"g":[""]},{"r":["pods/attach"],"v":["create","get"],"g":[""]},{"r":["pods/log"],"v":["get"],"g":[""]}]' \
  "Role verbs are exactly the k8s executor's"
rb="$(fleet RoleBinding)"
expect "$(echo "$rb" | yq '.metadata.namespace')" axl-runs "RoleBinding in the runs namespace"
expect "$(echo "$rb" | yq '.subjects[0].name + "@" + .subjects[0].namespace')" t-axle-fleet-node@axle "RoleBinding binds the node's ServiceAccount"
expect "$(fleet Role --set fleetNode.runsNamespace= | yq '.metadata.namespace')" axle "runs namespace defaults to the release's"
np="$(fleet NetworkPolicy)"
expect "$(echo "$np" | yq '.metadata.namespace')" axl-runs "NetworkPolicy in the runs namespace"
expect "$(echo "$np" | yq -o=json -I=0 '.spec.podSelector')" '{"matchExpressions":[{"key":"axl.run","operator":"Exists"}]}' \
  "NetworkPolicy selects the run pods (k8s.rs labels axl.run)"
expect "$(echo "$np" | yq '.spec.policyTypes | join(",")')" Ingress,Egress "NetworkPolicy governs ingress and egress"
expect "$(echo "$np" | yq '.spec | has("ingress")')" false "NetworkPolicy allows no ingress"
expect "$(echo "$np" | yq '.spec.egress[0].ports | map(.protocol + "/" + (.port | tostring)) | join(",")')" UDP/53,TCP/53 "egress to DNS"
expect "$(echo "$np" | yq '.spec.egress[1].to[0].podSelector.matchLabels | to_json(0)')" \
  "$(doc Service -f "$F" | yq '.spec.selector | to_json(0)')" "egress to the Axle server pods"
expect "$(echo "$np" | yq '.spec.egress[2].to[0].ipBlock.cidr')" 0.0.0.0/0 "egress to the internet"
expect "$(echo "$np" | yq '.spec.egress[2].to[0].ipBlock.except | join(",")')" \
  10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,100.64.0.0/10 "private, link-local and CGNAT ranges excluded"
expect "$(echo "$np" | yq '.spec.egress[2].ports | map(.protocol + "/" + (.port | tostring)) | join(",")')" TCP/443 "internet egress on 443 only"
expect "$(echo "$np" | yq '.spec.egress[3].to[0].ipBlock.cidr')" 10.20.0.0/16 "extraEgress appended"
expect "$(echo "$np" | yq '.spec.egress | length')" 4 "no other egress"
expect "$(fleet_kinds -f "$F" --set fleetNode.networkPolicy.enabled=false)" "ServiceAccount,Role,RoleBinding,Deployment" \
  "fleetNode.networkPolicy.enabled=false renders no NetworkPolicy"
out="$(render -f "$F" --set fleetNode.existingSecret= 2>&1)" && fail "fleetNode without existingSecret rendered"
has "$out" "fleetNode.enabled needs fleetNode.existingSecret" || fail "fleetNode secret message: $out"

# No rendered mapping sets a key twice (yq and Kubernetes would keep the last silently).
for args in "-f $CHART/ci/sqlite-values.yaml" "-f $CHART/ci/postgres-values.yaml" "-f $CHART/ci/metrics-values.yaml" \
  "-f $CHART/ci/postgres-ha-values.yaml" "-f $CHART/ci/fleet-node-values.yaml" "-f $CHART/ci/postgres-values.yaml --set embeddings.persistence.enabled=true" \
  "-f $P --set worker.enabled=true --set metrics.enabled=true --set metrics.serviceMonitor.enabled=true --set worker.replicaCount=2 --set autoscaling.enabled=true --set resources.requests.cpu=1"; do
  # shellcheck disable=SC2086
  render $args | python3 tests/helm/dupkeys.py || fail "duplicate keys rendering $args"
done

echo "helm: ok"
