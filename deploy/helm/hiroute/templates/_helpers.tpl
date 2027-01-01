{{- define "hiroute.validate" -}}
{{- $pg := .Values.postgresql -}}
{{- if and .Release.IsUpgrade (not .Values.phase) -}}
  {{- fail "set an explicit phase on upgrade to avoid removing active workloads" -}}
{{- end -}}
{{- $phase := .Values.phase | default "database" -}}
{{- $bootstrap := .Values.bootstrap | default dict -}}
{{- $management := ne $phase "database" -}}
{{- $gateway := has $phase (list "gateway" "serving") -}}
{{- $monitoring := .Values.monitoring | default dict -}}
{{- if and $gateway $monitoring.enabled -}}
  {{- $_ := required "set monitoring.serviceAccount to the collector identity" $monitoring.serviceAccount -}}
  {{- $_ := required "set monitoring.namespace to the collector namespace" $monitoring.namespace -}}
{{- end -}}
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
{{- if and $bootstrap.enabled $management (not .Values.management.paused) -}}
  {{- fail "bootstrap requires the database phase or a paused Management deployment" -}}
{{- end -}}
{{- if or $bootstrap.enabled $management -}}
  {{- $_ := required "set management.image to the qualified management build" .Values.management.image -}}
{{- end -}}
{{- if $management -}}
  {{- $secrets = append $secrets (required "set management.tlsSecret" .Values.management.tlsSecret) -}}
  {{- $secrets = append $secrets (required "set management.rootsSecret" .Values.management.rootsSecret) -}}
  {{- $secrets = append $secrets (required "set management.nodeCaSecret for node enrollment" .Values.management.nodeCaSecret) -}}
  {{- if and .Values.management.storage.existingClaim .Values.management.storage.storageClassName -}}
    {{- fail "set storageClassName only when creating a Management PVC" -}}
  {{- end -}}
{{- end -}}
{{- $deletion := .Values.redis.deletion | default dict -}}
{{- $billing := .Values.management.billingShadow | default dict -}}
{{- $gateways := .Values.gateways | default list -}}
{{- $gwNames := list -}}
{{- $gwWorkspaces := list -}}
{{- $gwJoinSecrets := list -}}
{{- $gwRedisSecrets := list -}}
{{- range $entry := $gateways -}}
  {{- $gwNames = append $gwNames $entry.name -}}
  {{- $gwWorkspaces = append $gwWorkspaces $entry.workspace -}}
  {{- if $gateway -}}
    {{- $join := required "set gateways[].joinTokenSecret for every gateway group" $entry.joinTokenSecret -}}
    {{- $gwJoinSecrets = append $gwJoinSecrets $join -}}
    {{- $secrets = append $secrets $join -}}
  {{- end -}}
  {{- if and (eq ($entry.traffic | default "") "accepted") (ne $phase "serving") -}}
    {{- fail "gateway traffic may be accepted only in serving phase" -}}
  {{- end -}}
  {{- $entryRedis := $entry.redis | default dict -}}
  {{- if $entryRedis.username -}}
    {{- if and $deletion.username (eq $entryRedis.username $deletion.username) -}}
      {{- fail "Management deletion Redis username must differ from the Gateway username" -}}
    {{- end -}}
    {{- if and $billing.username (eq $entryRedis.username $billing.username) -}}
      {{- fail "Management billing Redis username must differ from the Gateway username" -}}
    {{- end -}}
  {{- end -}}
  {{- if $entryRedis.existingSecret -}}
    {{- $gwRedisSecrets = append $gwRedisSecrets $entryRedis.existingSecret -}}
  {{- end -}}
{{- end -}}
{{- if ne (len $gwNames) (len (uniq $gwNames)) -}}
  {{- fail "gateway names must be unique" -}}
{{- end -}}
{{- if ne (len $gwWorkspaces) (len (uniq $gwWorkspaces)) -}}
  {{- fail "gateway workspaces must be unique" -}}
{{- end -}}
{{- if ne (len $gwJoinSecrets) (len (uniq $gwJoinSecrets)) -}}
  {{- fail "use a separate enrollment Secret for each gateway workspace" -}}
{{- end -}}
{{- if or $deletion.username $deletion.existingSecret -}}
  {{- $_ := required "set redis.deletion.username for Management shared deletion" $deletion.username -}}
  {{- $_ := required "set redis.deletion.existingSecret for Management shared deletion" $deletion.existingSecret -}}
  {{- $_ := required "set redis.url for Management shared deletion" .Values.redis.url -}}
  {{- $_ := required "set redis.prefix for Management shared deletion" .Values.redis.prefix -}}
  {{- if eq $deletion.username .Values.redis.username -}}
    {{- fail "Management deletion Redis username must differ from the Gateway username" -}}
  {{- end -}}
  {{- if has $deletion.existingSecret (concat (list .Values.redis.existingSecret (include "hiroute.redisContentSecret" .)) $gwRedisSecrets) -}}
    {{- fail "Management deletion Redis Secret must differ from Gateway and content-key Secrets" -}}
  {{- end -}}
  {{- $secrets = append $secrets $deletion.existingSecret -}}
{{- end -}}
{{- if or $billing.workspaces $billing.username $billing.existingSecret -}}
  {{- if not $billing.workspaces -}}
    {{- fail "set management.billingShadow.workspaces to a nonempty explicit allowlist" -}}
  {{- end -}}
  {{- $_ := required "set management.billingShadow.username" $billing.username -}}
  {{- $_ := required "set management.billingShadow.existingSecret" $billing.existingSecret -}}
  {{- $_ := required "set redis.url for Management shadow billing" .Values.redis.url -}}
  {{- $_ := required "set redis.prefix for Management shadow billing" .Values.redis.prefix -}}
  {{- if or (eq $billing.username .Values.redis.username) (eq $billing.username $deletion.username) -}}
    {{- fail "Management billing Redis username must differ from Gateway and deletion usernames" -}}
  {{- end -}}
  {{- if has $billing.existingSecret (concat (list .Values.redis.existingSecret (include "hiroute.redisContentSecret" .) $deletion.existingSecret) $gwRedisSecrets) -}}
    {{- fail "Management billing Redis Secret must differ from Gateway, deletion and content-key Secrets" -}}
  {{- end -}}
  {{- $secrets = append $secrets $billing.existingSecret -}}
{{- end -}}
{{- if $gateway -}}
  {{- $_ := required "set management.caConfigMap for Gateway RPC trust" .Values.management.caConfigMap -}}
  {{- $_ := required "set redis.url to the TLS endpoint" .Values.redis.url -}}
  {{- $_ := required "set redis.prefix" .Values.redis.prefix -}}
  {{- with include "hiroute.redisContentSecret" . -}}
    {{- $secrets = append $secrets . -}}
  {{- end -}}
  {{- if $gateways -}}
    {{- $usedGatewaySecrets := list -}}
    {{- range $entry := $gateways -}}
      {{- $img := $entry.image | default $.Values.gateway.image -}}
      {{- $_ := required "set gateway.image to the qualified gateway build" $img -}}
      {{- $entryRedis := $entry.redis | default dict -}}
      {{- $user := $entryRedis.username | default $.Values.redis.username -}}
      {{- $sec := $entryRedis.existingSecret | default $.Values.redis.existingSecret -}}
      {{- $_ := required "set redis.username" $user -}}
      {{- $_ := required "set redis.existingSecret" $sec -}}
      {{- $usedGatewaySecrets = append $usedGatewaySecrets $sec -}}
    {{- end -}}
    {{- range $sec := uniq $usedGatewaySecrets -}}
      {{- $secrets = append $secrets $sec -}}
    {{- end -}}
  {{- else -}}
    {{- $secrets = append $secrets (required "set gateway.joinTokenSecret for node enrollment" .Values.gateway.joinTokenSecret) -}}
    {{- $_ := required "set gateway.image to the qualified gateway build" .Values.gateway.image -}}
    {{- $_ := required "set redis.username" .Values.redis.username -}}
    {{- $secrets = append $secrets (required "set redis.existingSecret" .Values.redis.existingSecret) -}}
  {{- end -}}
{{- end -}}
{{- if ne (len $secrets) (len (uniq $secrets)) -}}
  {{- fail "use separate Secret objects for each credential mount" -}}
{{- end -}}
{{- if and (eq $phase "serving") .Values.management.paused -}}
  {{- fail "serving requires active Management" -}}
{{- end -}}
{{- $pausedGateway := and (eq $phase "gateway") .Values.management.paused -}}
{{- if and $pausedGateway (not .Values.management.gatewayDrained) -}}
  {{- fail "close the Gateway Service and verify request and usage drain before setting management.gatewayDrained=true" -}}
{{- end -}}
{{- if and .Values.management.gatewayDrained (not $pausedGateway) -}}
  {{- fail "management.gatewayDrained may be set only during paused Gateway maintenance" -}}
{{- end -}}
{{- if $pausedGateway -}}
  {{- if $gateways -}}
    {{- range $entry := $gateways -}}
      {{- $svcName := printf "hiroute-gateway-%s" $entry.name -}}
      {{- with (lookup "v1" "Service" $.Release.Namespace $svcName) -}}
        {{- if not (deepEqual (dig "spec" "selector" (dict) .)
                             (dict "app.kubernetes.io/name" "hiroute-gateway" "app.kubernetes.io/instance" $svcName "hiroute.io/traffic" "closed")) -}}
          {{- fail "close the existing Gateway Service in a separate upgrade before pausing Management" -}}
        {{- end -}}
      {{- end -}}
    {{- end -}}
  {{- else -}}
    {{- with (lookup "v1" "Service" .Release.Namespace "hiroute-gateway") -}}
      {{- if not (deepEqual (dig "spec" "selector" (dict) .)
                           (dict "app.kubernetes.io/name" "hiroute-gateway" "hiroute.io/traffic" "closed")) -}}
        {{- fail "close the existing Gateway Service in a separate upgrade before pausing Management" -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- if and (eq $phase "serving") .Release.IsInstall -}}
  {{- fail "serving requires an upgrade after staged acceptance" -}}
{{- end -}}
{{- end -}}

{{- define "hiroute.redisContentSecret" -}}
{{- $config := .Values.redis.contentEncryption | default dict -}}
{{- if $config.enabled -}}
  {{- required "set redis.contentEncryption.existingSecret when encryption is enabled" $config.existingSecret -}}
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
    "pool_max_size" $pg.poolMaxSize "acquire_timeout_ms" 1000
    "connect_timeout_ms" 2000 "statement_timeout_ms" $pg.statementTimeoutMs | mustToPrettyJson -}}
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
