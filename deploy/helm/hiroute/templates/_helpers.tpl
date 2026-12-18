{{- define "hiroute.validate" -}}
{{- $pg := .Values.postgresql -}}
{{- $phase := .Values.phase -}}
{{- $management := ne $phase "database" -}}
{{- $gateway := has $phase (list "gateway" "serving") -}}
{{- if eq $pg.mode "bundled" -}}
  {{- if or $pg.external (not $pg.bundled) -}}
    {{- fail "bundled PostgreSQL requires postgresql.bundled and an empty postgresql.external" -}}
  {{- end -}}
{{- else if eq $pg.mode "external" -}}
  {{- if or $pg.bundled (not $pg.external) -}}
    {{- fail "external PostgreSQL requires postgresql.external and an empty postgresql.bundled" -}}
  {{- end -}}
{{- else -}}
  {{- fail "set postgresql.mode to bundled or external" -}}
{{- end -}}
{{- if eq $pg.migrationRole $pg.runtimeRole -}}
  {{- fail "PostgreSQL migration and runtime roles must differ" -}}
{{- end -}}
{{- $secrets := list (required "set postgresql.migrationSecret" $pg.migrationSecret) (required "set postgresql.runtimeSecret" $pg.runtimeSecret) -}}
{{- $_ := required "set postgresql.caConfigMap" $pg.caConfigMap -}}
{{- if eq $pg.mode "bundled" -}}
  {{- $secrets = append $secrets $pg.bundled.tlsSecret -}}
  {{- if and $pg.bundled.storage.existingClaim $pg.bundled.storage.storageClassName -}}
    {{- fail "set storageClassName only when creating a PostgreSQL PVC" -}}
  {{- end -}}
{{- end -}}
{{- if and .Values.bootstrap.runId $management (not .Values.management.paused) -}}
  {{- fail "bootstrap requires the database phase or a paused Management deployment" -}}
{{- end -}}
{{- if or .Values.bootstrap.runId $management -}}
  {{- $_ := required "set management.image to the qualified management build" .Values.management.image -}}
{{- end -}}
{{- if $management -}}
  {{- $secrets = append $secrets (required "set management.tlsSecret" .Values.management.tlsSecret) -}}
  {{- $secrets = append $secrets (required "set management.rootsSecret" .Values.management.rootsSecret) -}}
  {{- if and .Values.management.storage.existingClaim .Values.management.storage.storageClassName -}}
    {{- fail "set storageClassName only when creating a Management PVC" -}}
  {{- end -}}
{{- end -}}
{{- if $gateway -}}
  {{- $_ := required "set gateway.image to the qualified gateway build" .Values.gateway.image -}}
  {{- $_ := required "set management.caConfigMap for Gateway RPC trust" .Values.management.caConfigMap -}}
  {{- $_ := required "set redis.url to the TLS endpoint" .Values.redis.url -}}
  {{- $_ := required "set redis.username" .Values.redis.username -}}
  {{- $_ := required "set redis.prefix" .Values.redis.prefix -}}
  {{- $secrets = append $secrets (required "set redis.existingSecret" .Values.redis.existingSecret) -}}
  {{- with include "hiroute.redisContentSecret" . -}}
    {{- $secrets = append $secrets . -}}
  {{- end -}}
{{- end -}}
{{- if ne (len $secrets) (len (uniq $secrets)) -}}
  {{- fail "use separate Secret objects for each credential mount" -}}
{{- end -}}
{{- $registrar := .Values.walRegistrar | default dict -}}
{{- if $registrar.enabled -}}
  {{- if or (not $gateway) .Values.management.paused (ne .Values.management.walAuthority "reload") -}}
    {{- fail "walRegistrar requires gateway or serving phase, active Management and reload WAL authority" -}}
  {{- end -}}
  {{- range $field := list "image" "managementPod" "authorityUID" "gatewayStatefulSetUID" "managementDeploymentUID" -}}
    {{- $_ := required (printf "set walRegistrar.%s before enabling the registrar" $field) (get $registrar $field) -}}
  {{- end -}}
{{- end -}}
{{- if and (eq $phase "serving") (or .Values.management.paused (eq .Values.management.walAuthority "sync-only")) -}}
  {{- fail "serving requires active Management and installed WAL authority" -}}
{{- end -}}
{{- if and (eq $phase "serving") .Release.IsInstall -}}
  {{- fail "serving requires an upgrade after staged WAL acceptance" -}}
{{- end -}}
{{- end -}}

{{/* Older releases used a nonempty contentKeySecret as their only opt-in. */}}
{{- define "hiroute.redisContentSecret" -}}
{{- $legacy := .Values.redis.contentKeySecret | default "" -}}
{{- $config := .Values.redis.contentEncryption | default dict -}}
{{- if and $legacy $config.existingSecret (ne $legacy $config.existingSecret) -}}
  {{- fail "redis.contentKeySecret and redis.contentEncryption.existingSecret disagree" -}}
{{- end -}}
{{- if or $config.enabled $legacy -}}
  {{- required "set redis.contentEncryption.existingSecret when encryption is enabled" (coalesce $config.existingSecret $legacy) -}}
{{- end -}}
{{- end -}}

{{- define "hiroute.appPodSecurity" -}}
{{- $nonRoot := dig "runAsNonRoot" true (.Values.securityContext | default dict) -}}
runAsNonRoot: {{ $nonRoot }}
{{- if $nonRoot }}
runAsUser: 10001
runAsGroup: 10001
{{- end }}
fsGroup: 10001
fsGroupChangePolicy: OnRootMismatch
seccompProfile: {type: RuntimeDefault}
{{- end -}}

{{- define "hiroute.containerSecurity" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
capabilities: {drop: ["ALL"]}
{{- end -}}

{{- define "hiroute.imagePullSecrets" -}}
{{- with .Values.imagePullSecrets }}
imagePullSecrets:
{{- range . }}
  - name: {{ . | quote }}
{{- end }}
{{- end }}
{{- end -}}

{{- define "hiroute.claim" -}}
accessModes: [ReadWriteOnce]
{{- with .storageClassName }}
storageClassName: {{ . | quote }}
{{- end }}
resources:
  requests:
    storage: {{ .size | quote }}
{{- end -}}

{{- define "hiroute.pgConfig" -}}
{{- $pg := .root.Values.postgresql -}}
{{- $host := printf "hiroute-postgres.%s.svc" .root.Release.Namespace -}}
{{- $port := 5432 -}}
{{- if eq $pg.mode "external" -}}
  {{- $host = $pg.external.host -}}
  {{- $port = $pg.external.port -}}
{{- end -}}
{{- $user := ternary $pg.migrationRole $pg.runtimeRole (eq .role "migration") -}}
{{- dict "host" $host "port" $port "database" $pg.database "username" $user "schema" $pg.schema
    "password_file" (printf "/run/pg-%s/password" .role) "ca_file" "/run/pg-ca/ca.pem"
    "pool_max_size" $pg.poolMaxSize "acquire_timeout_ms" $pg.acquireTimeoutMs
    "connect_timeout_ms" $pg.connectTimeoutMs "statement_timeout_ms" $pg.statementTimeoutMs | mustToPrettyJson -}}
{{- end -}}

{{- define "hiroute.pgRuntimeVolumes" -}}
- name: pg-runtime-config
  configMap: {name: hiroute-pg-runtime-config}
- name: pg-ca
  configMap:
    name: {{ .Values.postgresql.caConfigMap | quote }}
    items: [{key: ca.pem, path: ca.pem}]
- name: pg-runtime
  secret:
    secretName: {{ .Values.postgresql.runtimeSecret | quote }}
    defaultMode: 0440
    items: [{key: password, path: password}]
{{- end -}}

{{- define "hiroute.pgRuntimeMounts" -}}
- {name: pg-runtime-config, mountPath: /run/pg-config, readOnly: true}
- {name: pg-ca, mountPath: /run/pg-ca, readOnly: true}
- {name: pg-runtime, mountPath: /run/pg-runtime, readOnly: true}
{{- end -}}
