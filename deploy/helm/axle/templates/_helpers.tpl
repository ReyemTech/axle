{{- define "axle.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "axle.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/* The metrics Service: the fullname cut to 55 characters so the name stays within 63. */}}
{{- define "axle.metricsServiceName" -}}
{{- printf "%s-metrics" (include "axle.fullname" . | trunc 55 | trimSuffix "-") }}
{{- end }}

{{- define "axle.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "axle.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "axle.selectorLabels" -}}
app.kubernetes.io/name: {{ include "axle.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "axle.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "axle.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/* Name of the Secret holding the admin secret: the existing one, or the generated one. */}}
{{- define "axle.adminSecretName" -}}
{{- default (include "axle.fullname" .) .Values.ui.auth.secret.existingSecret }}
{{- end }}

{{/* AXL_UI_AUTH for ui.auth.mode. */}}
{{- define "axle.uiAuth" -}}
{{- $mode := .Values.ui.auth.mode -}}
{{- if eq $mode "trustedHeader" }}trusted-header{{ else }}{{ $mode }}{{ end -}}
{{- end }}

{{/* Fails the render on ui.auth combinations that cannot work. */}}
{{- define "axle.validateUi" -}}
{{- $auth := .Values.ui.auth -}}
{{- if eq $auth.mode "secret" -}}
{{- if and $auth.secret.value $auth.secret.existingSecret -}}
{{- fail "ui.auth.secret: set either value or existingSecret, not both" -}}
{{- end -}}
{{- if and $auth.secret.value (lt (len (trim $auth.secret.value)) 16) -}}
{{- fail "ui.auth.secret.value must be at least 16 characters" -}}
{{- end -}}
{{- end -}}
{{- if and (eq $auth.mode "trustedHeader") (not (trim $auth.trustedHeader.name)) -}}
{{- fail "ui.auth.mode=trustedHeader needs ui.auth.trustedHeader.name (the header your auth proxy sets)" -}}
{{- end -}}
{{- if and (ne $auth.mode "trustedHeader") (trim $auth.trustedHeader.name) -}}
{{- fail (printf "ui.auth.trustedHeader.name is set but ui.auth.mode is %s; set mode: trustedHeader to use it" $auth.mode) -}}
{{- end -}}
{{- end }}

{{/* AXL_ALLOWED_HOSTS: ingress hosts, the in-cluster service names and ui.allowedHosts. */}}
{{- define "axle.allowedHosts" -}}
{{- $svc := include "axle.fullname" . -}}
{{- $ns := .Release.Namespace -}}
{{- $hosts := list $svc (printf "%s.%s" $svc $ns) (printf "%s.%s.svc" $svc $ns) (printf "%s.%s.svc.cluster.local" $svc $ns) -}}
{{- if .Values.ingress.enabled -}}
{{- range .Values.ingress.hosts -}}
{{- $hosts = append $hosts .host -}}
{{- end -}}
{{- end -}}
{{- range .Values.ui.allowedHosts -}}
{{- $hosts = append $hosts . -}}
{{- end -}}
{{- $hosts | uniq | join "," -}}
{{- end }}

{{/* AXL_COOKIE_SECURE: explicit value, else on when the ingress terminates TLS. */}}
{{- define "axle.cookieSecure" -}}
{{- if kindIs "invalid" .Values.ui.cookieSecure -}}
{{- if and .Values.ingress.enabled .Values.ingress.tls }}true{{ else }}false{{ end -}}
{{- else -}}
{{- .Values.ui.cookieSecure -}}
{{- end -}}
{{- end }}

{{/* AXL_TRUSTED_PROXY_HEADER: explicit value ("" disables), else X-Forwarded-For behind an ingress. */}}
{{- define "axle.trustedProxyHeader" -}}
{{- if kindIs "invalid" .Values.trustedProxyHeader -}}
{{- if .Values.ingress.enabled }}X-Forwarded-For{{ end -}}
{{- else -}}
{{- trim .Values.trustedProxyHeader -}}
{{- end -}}
{{- end }}

{{/* AXL_PUBLIC_URL: explicit publicUrl, else derived from the first ingress host, else empty. */}}
{{- define "axle.publicUrl" -}}
{{- if .Values.publicUrl -}}
{{- .Values.publicUrl -}}
{{- else if .Values.ingress.enabled -}}
{{- $host := "" -}}
{{- range .Values.ingress.hosts -}}
{{- if and (not $host) .host -}}{{- $host = .host -}}{{- end -}}
{{- end -}}
{{- if $host -}}
{{- if .Values.ingress.tls }}https{{ else }}http{{ end }}://{{ $host }}
{{- end -}}
{{- end -}}
{{- end }}

{{/* The worker Deployment's selector labels: another name, so the main Service, PDB and
metrics Service never select worker pods. */}}
{{- define "axle.workerSelectorLabels" -}}
{{ include "axle.workerBaseLabels" . }}
app.kubernetes.io/component: worker
{{- end }}

{{/* The worker's name and instance labels, without a component: each object adds its own
component exactly once. */}}
{{- define "axle.workerBaseLabels" -}}
app.kubernetes.io/name: {{ include "axle.name" . | trunc 56 | trimSuffix "-" }}-worker
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/* The worker objects' labels without a component (see axle.workerBaseLabels). */}}
{{- define "axle.workerCommonLabels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "axle.workerBaseLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "axle.workerLabels" -}}
{{ include "axle.workerCommonLabels" . }}
app.kubernetes.io/component: worker
{{- end }}

{{/* The worker Deployment's name: the fullname cut to 56 characters plus -worker. */}}
{{- define "axle.workerName" -}}
{{- printf "%s-worker" (include "axle.fullname" . | trunc 56 | trimSuffix "-") }}
{{- end }}

{{/* The worker metrics Service: the fullname cut to 48 characters plus -worker-metrics. */}}
{{- define "axle.workerMetricsServiceName" -}}
{{- printf "%s-worker-metrics" (include "axle.fullname" . | trunc 48 | trimSuffix "-") }}
{{- end }}

{{/* The web Deployment's smallest replica count: autoscaling.minReplicas while the
autoscaler is on, else replicaCount. */}}
{{- define "axle.webMinReplicas" -}}
{{- if .Values.autoscaling.enabled }}{{ int .Values.autoscaling.minReplicas }}{{ else }}{{ int .Values.replicaCount }}{{ end -}}
{{- end }}

{{/* Fails the render on worker and autoscaling settings that cannot work. */}}
{{- define "axle.validateWorker" -}}
{{- if and .Values.worker.enabled (ne .Values.database.mode "postgres") -}}
{{- fail "worker.enabled needs database.mode=postgres: SQLite is one file on one volume, which a separate worker pod cannot share" -}}
{{- end -}}
{{- if and .Values.autoscaling.enabled (not .Values.worker.enabled) -}}
{{- fail "autoscaling.enabled needs worker.enabled: the autoscaler scales the web Deployment, whose pods then run no background work" -}}
{{- end -}}
{{- if .Values.autoscaling.enabled -}}
{{- /* Read only here: resources or requests may be null when the autoscaler is off.
The request must be positive. Rather than list zero spellings (0, +0, -0, 0.0, .0, 000m,
0e3, 0n, 0u, 0Ki, ...), take the mantissa: trim, refuse a sign of minus, drop a plus, cut at
the first letter (an exponent or a suffix), and require a digit from 1 to 9 in what is left.
Anything else renders; the API server validates the quantity. A numeric zero is empty after
`default`, so it is refused as missing. */ -}}
{{- $requests := (.Values.resources | default dict).requests | default dict -}}
{{- $cpu := trim (toString (get $requests "cpu" | default "")) -}}
{{- $mantissa := regexReplaceAll "[A-Za-z].*$" (trimPrefix "+" $cpu) "" -}}
{{- if or (hasPrefix "-" $cpu) (hasPrefix "-" $mantissa) (not (regexMatch "[1-9]" $mantissa)) -}}
{{- fail "autoscaling.enabled needs a positive resources.requests.cpu (such as 250m or 1): the autoscaler scales on CPU use as a share of the request, so without one it never scales" -}}
{{- end -}}
{{- end -}}
{{- if and .Values.autoscaling.enabled (gt (int .Values.autoscaling.minReplicas) (int .Values.autoscaling.maxReplicas)) -}}
{{- fail "autoscaling.minReplicas must not exceed autoscaling.maxReplicas" -}}
{{- end -}}
{{- if .Values.worker.enabled -}}
{{- range .Values.extraEnv -}}
{{- if eq .name "AXL_ROLE" -}}
{{- fail "extraEnv must not set AXL_ROLE with worker.enabled: the chart sets web and worker on the two Deployments" -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end }}

{{/* The TEI embeddings objects' name: the fullname cut to 52 characters plus -embeddings. */}}
{{- define "axle.embeddingsName" -}}
{{- printf "%s-embeddings" (include "axle.fullname" . | trunc 52 | trimSuffix "-") }}
{{- end }}

{{/* TEI's selector labels: another name, so no Axle Service, PDB or spread selects its pods. */}}
{{- define "axle.embeddingsSelectorLabels" -}}
app.kubernetes.io/name: {{ include "axle.name" . | trunc 52 | trimSuffix "-" }}-embeddings
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: embeddings
{{- end }}

{{- define "axle.embeddingsLabels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "axle.embeddingsSelectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/* The endpoint knowledge.embeddings_endpoint should name: the external one, else the in-chart TEI Service. */}}
{{- define "axle.embeddingsEndpoint" -}}
{{- with trim .Values.embeddings.externalEndpoint -}}
{{- . -}}
{{- else -}}
http://{{ include "axle.embeddingsName" . }}.{{ .Release.Namespace }}.svc:8080
{{- end -}}
{{- end }}

{{/* Threads and database pool env (server.workerThreads, database.pool*), each only when set
and not already in extraEnv. Takes (dict "root" $ "extraNames" $extraNames). */}}
{{- define "axle.concurrencyEnv" -}}
{{- $v := .root.Values -}}
{{- range $name, $value := dict "AXL_WORKER_THREADS" $v.server.workerThreads "AXL_DB_POOL_SIZE" $v.database.poolSize "AXL_DB_MIN_CONNECTIONS" $v.database.minConnections "AXL_DB_IDLE_TIMEOUT_SECS" $v.database.idleTimeoutSeconds }}
{{- if and (not (kindIs "invalid" $value)) (not (has $name $.extraNames)) }}
- name: {{ $name }}
  value: {{ $value | int64 | toString | quote }}
{{- end }}
{{- end }}
{{- end }}

{{/* The fleet node objects' name: the fullname cut to 52 characters plus -fleet-node. */}}
{{- define "axle.fleetNodeName" -}}
{{- printf "%s-fleet-node" (include "axle.fullname" . | trunc 52 | trimSuffix "-") }}
{{- end }}

{{/* The fleet node's selector labels: another name, so no Axle Service, PDB or spread selects its pod. */}}
{{- define "axle.fleetNodeSelectorLabels" -}}
app.kubernetes.io/name: {{ include "axle.name" . | trunc 52 | trimSuffix "-" }}-fleet-node
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/component: fleet-node
{{- end }}

{{- define "axle.fleetNodeLabels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{ include "axle.fleetNodeSelectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/* The namespace the fleet node starts its run pods in: fleetNode.runsNamespace, else the release's. */}}
{{- define "axle.fleetNodeRunsNamespace" -}}
{{- .Values.fleetNode.runsNamespace | default .Release.Namespace -}}
{{- end }}
