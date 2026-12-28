#!/usr/bin/env bash
#
# Chart render assertions: cases where `helm lint` passes but the rendered
# output is wrong. Run from anywhere:  bash deploy/helm/render-tests.sh
#
# The chart is otherwise only exercised by the kind smoke test in
# deploy-test.yml, which installs one values combination. These cover the
# combinations that install does not reach.
set -euo pipefail

CHART="$(cd "$(dirname "${BASH_SOURCE[0]}")/ourios" && pwd)"
failures=0

# Rendered env of one workload, as "NAME=value" lines in DOCUMENT ORDER
# (order is part of the contract: k8s resolves duplicate env names to the
# last entry, which is how a role-level extraEnv overrides a global one).
# POSIX sed only, so this runs the same on a maintainer's macOS and on the
# Linux runner.
workload_env() {
  local template="$1"; shift
  helm template t "$CHART" --show-only "templates/$template" "$@" \
    | sed -n '/^ *- name: /{N;s/^ *- name: \([A-Z0-9_]*\)\n *value: "\{0,1\}\([^"]*\)"\{0,1\}$/\1=\2/p;}'
}

# Rendered envFrom source names of one workload, in document order.
workload_envfrom() {
  local template="$1"; shift
  helm template t "$CHART" --show-only "templates/$template" "$@" \
    | sed -n '/^ *envFrom:/,/^ *[a-z]*:$/p' \
    | sed -n 's/^ *name: "\{0,1\}\([^"]*\)"\{0,1\}$/\1/p'
}

check() {
  local desc="$1" want="$2" got="$3"
  if [[ "$got" == "$want" ]]; then
    printf 'ok    %s\n' "$desc"
  else
    printf 'FAIL  %s\n      want: %s\n      got:  %s\n' \
      "$desc" "$(printf '%s' "$want" | tr '\n' '|')" "$(printf '%s' "$got" | tr '\n' '|')"
    failures=$((failures + 1))
  fi
}

# --- OTEL_* env -------------------------------------------------------------

# Defaults must add no OTEL_* env at all: the SDK's behaviour is configured
# through its own OTEL_* variables via extraEnv, never through chart defaults.
check "defaults render no OTEL_* env" "" \
  "$(workload_env receiver-statefulset.yaml | grep '^OTEL_' || true)"

# The endpoint is the one OTel knob the chart models (deployment topology).
check "exporterEndpoint renders" \
  "OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4317" \
  "$(workload_env querier-deployment.yaml --set otel.exporterEndpoint=http://collector:4317 | grep '^OTEL_')"

# Regression (#644): `helm upgrade --reuse-values` from an older release can
# carry an `otel` shape without current keys — or no `otel` at all. Renders
# must not nil-pointer.
check "upgrade path: whole otel map absent" "" \
  "$(workload_env receiver-statefulset.yaml --set otel=null | grep '^OTEL_' || true)"

# --- extraEnv passthrough ---------------------------------------------------

check "global extraEnv passes through verbatim" \
  "OTEL_TRACES_SAMPLER=parentbased_traceidratio
OTEL_TRACES_SAMPLER_ARG=0.01" \
  "$(workload_env compactor-deployment.yaml \
      --set 'extraEnv[0].name=OTEL_TRACES_SAMPLER' \
      --set 'extraEnv[0].value=parentbased_traceidratio' \
      --set 'extraEnv[1].name=OTEL_TRACES_SAMPLER_ARG' \
      --set-string 'extraEnv[1].value=0.01' | grep '^OTEL_')"

# Regression: the global extraEnv is appended after the chart's own env entries
# (OTEL_EXPORTER_OTLP_ENDPOINT, AWS_DEFAULT_REGION). Its first entry must start
# on a new line, or the workload fails to render as YAML ("block sequence
# entries are not allowed in this context").
for template in receiver-statefulset.yaml querier-deployment.yaml compactor-deployment.yaml; do
  check "global extraEnv after exporterEndpoint ($template)" \
    "OTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4317
OTEL_RESOURCE_ATTRIBUTES=service.namespace=obs" \
    "$(workload_env "$template" --set otel.exporterEndpoint=http://collector:4317 \
        --set 'extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES' \
        --set 'extraEnv[0].value=service.namespace=obs' | grep '^OTEL_')"
done
check "global extraEnv after the S3 region" \
  "AWS_DEFAULT_REGION=eu-north-1
OTEL_RESOURCE_ATTRIBUTES=service.namespace=obs" \
  "$(workload_env querier-deployment.yaml --set storage.backend=s3 \
      --set storage.s3.bucket=logs --set storage.s3.region=eu-north-1 \
      --set 'extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES' \
      --set 'extraEnv[0].value=service.namespace=obs' | grep -E '^(AWS_DEFAULT_REGION|OTEL_)')"

# A role's extraEnv lands only on that role's workload.
check "role extraEnv is scoped to its workload (present on querier)" \
  "OTEL_RESOURCE_ATTRIBUTES=service.namespace=query" \
  "$(workload_env querier-deployment.yaml \
      --set 'querier.extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES' \
      --set 'querier.extraEnv[0].value=service.namespace=query' | grep '^OTEL_')"
check "role extraEnv is scoped to its workload (absent on receiver)" "" \
  "$(workload_env receiver-statefulset.yaml \
      --set 'querier.extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES' \
      --set 'querier.extraEnv[0].value=service.namespace=query' | grep '^OTEL_' || true)"

# Two roles setting DIFFERENT values for the SAME key must not interfere,
# and a role entry must render AFTER the global one (k8s: last entry wins),
# so a role-level value overrides a global default for the same name.
dup_args=(
  --set 'extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES'
  --set 'extraEnv[0].value=deployment.environment.name=dev'
  --set 'receiver.extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES'
  --set 'receiver.extraEnv[0].value=deployment.environment.name=ingest'
  --set 'querier.extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES'
  --set 'querier.extraEnv[0].value=deployment.environment.name=query'
)
check "duplicate key: receiver's own value renders after the global" \
  "OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=dev
OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=ingest" \
  "$(workload_env receiver-statefulset.yaml "${dup_args[@]}" | grep '^OTEL_')"
check "duplicate key: querier's own value renders after the global" \
  "OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=dev
OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=query" \
  "$(workload_env querier-deployment.yaml "${dup_args[@]}" | grep '^OTEL_')"
check "duplicate key: compactor gets only the global" \
  "OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=dev" \
  "$(workload_env compactor-deployment.yaml "${dup_args[@]}" | grep '^OTEL_')"

# The s3 credentials envFrom is deliberately outside this feature's scope —
# assert the per-role env work left it exactly as it was.
check "s3 existingSecret envFrom is untouched" \
  "s3-creds" \
  "$(workload_envfrom receiver-statefulset.yaml \
      --set storage.backend=s3 --set storage.s3.bucket=b \
      --set storage.s3.existingSecret=s3-creds \
      --set 'receiver.extraEnv[0].name=OTEL_RESOURCE_ATTRIBUTES' \
      --set 'receiver.extraEnv[0].value=x=y')"

# --- RFC 0059 template-id bootstrap ------------------------------------------

# The chart runs the binary with --config, which reads no bare env var, so
# the authorisation must reach the receiver's rendered config.
receiver_config() {
  helm template t "$CHART" --show-only templates/configmap.yaml "$@" \
    | sed -n '/receiver:/,/compaction:/p'
}
check "bootstrap authorisation is off by default" "" \
  "$(receiver_config | grep 'template_ids_allow_bootstrap' || true)"
check "templateIdsAllowBootstrap renders into the receiver config" \
  "template_ids_allow_bootstrap: true" \
  "$(receiver_config --set receiver.templateIdsAllowBootstrap=true \
      | grep -o 'template_ids_allow_bootstrap: true')"

# --- RFC 0063 flush age --------------------------------------------------------

# The age reaches the receiver through extraEnv: the rendered config carries
# an ${env:…:-} reference, which resolves empty (the default) when unset.
check "the flush age is an env reference in the receiver config" \
  'max_buffer_age_secs: "${env:OURIOS_RECEIVER_MAX_BUFFER_AGE_SECS:-}"' \
  "$(receiver_config | grep -o 'max_buffer_age_secs: .*')"
check "receiver extraEnv carries the flush age to the receiver" \
  "OURIOS_RECEIVER_MAX_BUFFER_AGE_SECS=10" \
  "$(workload_env receiver-statefulset.yaml \
      --set 'receiver.extraEnv[0].name=OURIOS_RECEIVER_MAX_BUFFER_AGE_SECS' \
      --set-string 'receiver.extraEnv[0].value=10' | grep '^OURIOS_RECEIVER_MAX')"

# --- RFC 0061 request-size limit -------------------------------------------

# Like the flush age, the limit reaches the receiver through extraEnv and an
# ${env:…:-} reference that resolves empty (the default) when unset.
check "the request-size limit is an env reference in the receiver config" \
  'max_request_bytes: "${env:OURIOS_RECEIVER_MAX_REQUEST_BYTES:-}"' \
  "$(receiver_config | grep -o 'max_request_bytes: .*')"
check "receiver extraEnv carries the request-size limit to the receiver" \
  "OURIOS_RECEIVER_MAX_REQUEST_BYTES=8388608" \
  "$(workload_env receiver-statefulset.yaml \
      --set 'receiver.extraEnv[0].name=OURIOS_RECEIVER_MAX_REQUEST_BYTES' \
      --set-string 'receiver.extraEnv[0].value=8388608' | grep '^OURIOS_RECEIVER_MAX')"

# --- receiver startup probe --------------------------------------------------

# Startup recovery (WAL replay, the RFC 0059 bootstrap scan) runs before the
# OTLP port opens; the startup probe must hold the liveness probe off.
receiver_startup_probe() {
  helm template t "$CHART" --show-only templates/receiver-statefulset.yaml "$@" \
    | sed -n '/startupProbe:/,/readinessProbe:/p' \
    | sed -nE 's/^ *(port|periodSeconds|failureThreshold): (.*)$/\1=\2/p'
}
check "receiver startup probe defaults to one hour on the OTLP/HTTP port" \
  "port=otlp-http
periodSeconds=10
failureThreshold=360" \
  "$(receiver_startup_probe)"
check "receiver startup probe budget is configurable" \
  "port=otlp-http
periodSeconds=30
failureThreshold=720" \
  "$(receiver_startup_probe --set receiver.startupProbe.periodSeconds=30 \
      --set receiver.startupProbe.failureThreshold=720)"
check "upgrade path: startupProbe map absent" \
  "port=otlp-http
periodSeconds=10
failureThreshold=360" \
  "$(receiver_startup_probe --set receiver.startupProbe=null)"

# NOTES states the budget the probe renders, defaulting each field the
# same way, so a map carrying only one key (a --reuse-values upgrade that
# set one) reports the real product.
startup_budget_note() {
  helm install t "$CHART" --dry-run=client "$@" \
    | sed -n 's/.*startup probe allows it and WAL replay \([0-9]*s\),.*/\1/p'
}
check "NOTES states the default startup budget" "3600s" "$(startup_budget_note)"
check "NOTES budget with only failureThreshold set" "7200s" \
  "$(startup_budget_note --set receiver.startupProbe.periodSeconds=null \
      --set receiver.startupProbe.failureThreshold=720)"
check "NOTES budget with only periodSeconds set" "10800s" \
  "$(startup_budget_note --set receiver.startupProbe.failureThreshold=null \
      --set receiver.startupProbe.periodSeconds=30)"

# --- default render is pinned -------------------------------------------------

# The security surface is opt-in: a default install must render exactly what
# it rendered before it existed. The chart/app version labels move with every
# release, so they are dropped before the comparison, and the default image
# tag (the appVersion) is masked here and pinned by its own check below. A
# deliberate change to the default render regenerates the golden file:
#   UPDATE_GOLDEN=1 bash deploy/helm/render-tests.sh
GOLDEN="$(dirname "${BASH_SOURCE[0]}")/testdata/default-render.yaml"
APP_VERSION="$(sed -n 's/^appVersion: "\{0,1\}\([^"]*\)"\{0,1\}$/\1/p' "$CHART/Chart.yaml")"
# Blank lines are dropped: Helm versions disagree on whether a blank line
# precedes each `---` separator, and they carry no meaning in the manifests.
default_render() {
  helm template t "$CHART" | grep -v -e 'helm.sh/chart:' -e 'app.kubernetes.io/version:' -e '^$' \
    | sed "s#^\( *image: ghcr.io/jensholdgaard/ourios\):$APP_VERSION\$#\1:<appVersion>#"
}
# Compare what the command after `$1`, the golden file, renders with it.
# The render goes to a temporary file first: with UPDATE_GOLDEN=1 the golden
# is replaced only by a render that succeeded, and a mismatch is reported
# without the diagnostic pipeline ending the script under errexit.
check_golden() {
  local golden="$1" rendered
  shift
  rendered="$(mktemp)"
  if ! "$@" > "$rendered"; then
    printf 'FAIL  rendering %s failed\n' "${golden##*/}"
    failures=$((failures + 1))
    rm -f "$rendered"
    return
  fi
  if [[ -n "${UPDATE_GOLDEN:-}" ]]; then
    # Staged beside the golden and renamed over it: a rename on one
    # filesystem replaces it whole, where a copy truncates it first.
    local staged="$golden.new"
    cp "$rendered" "$staged" && mv "$staged" "$golden"
  fi
  if diff -u "$golden" "$rendered" >/dev/null; then
    printf 'ok    %s\n' "render matches testdata/${golden##*/}"
  else
    printf 'FAIL  render differs from testdata/%s:\n' "${golden##*/}"
    { diff -u "$golden" "$rendered" | sed 's/^/      /' | head -40; } || true
    failures=$((failures + 1))
  fi
  rm -f "$rendered"
}
check_golden "$GOLDEN" default_render

# --- image tag and pod security ----------------------------------------------

workload_images() {
  helm template t "$CHART" "$@" \
    | sed -n 's/^ *image: \(ghcr\.io\/jensholdgaard\/ourios:.*\)$/\1/p' | sort -u
}
check "the image tag defaults to the chart appVersion" \
  "ghcr.io/jensholdgaard/ourios:$APP_VERSION" "$(workload_images)"
check "image.tag overrides the appVersion" \
  "ghcr.io/jensholdgaard/ourios:0.16.0-static" \
  "$(workload_images --set image.tag=0.16.0-static)"
for template in receiver-statefulset.yaml querier-deployment.yaml compactor-deployment.yaml; do
  check "$template runs under the RuntimeDefault seccomp profile" "type: RuntimeDefault" \
    "$(helm template t "$CHART" --show-only "templates/$template" \
        | sed -n '/^ *seccompProfile:$/{n;s/^ *//p;}')"
done

# --- auth, TLS, MCP, OpenFGA -------------------------------------------------

# A render that must fail, and the substring its error must carry.
check_fails() {
  local desc="$1" want="$2"; shift 2
  local out
  if out="$(helm template t "$CHART" "$@" 2>&1)"; then
    check "$desc" "render fails" "render succeeded"
  elif [[ "$out" == *"$want"* ]]; then
    check "$desc" "x" "x"
  else
    check "$desc" "error containing: $want" "$out"
  fi
}

# One role's rendered config file (the ConfigMap key), parsed out of the
# block scalar by its 4-space indent.
role_config() {
  local role="$1"; shift
  helm template t "$CHART" --show-only templates/configmap.yaml "$@" \
    | sed -n "/^  $role.yaml: |/,/^  [a-z]*\.yaml: |/p" \
    | sed -n 's/^    //p'
}

# Sentinel strings standing in for secret material. The chart never sees a
# secret value, only the Secret's name and key, so none of these may reach a
# rendered ConfigMap.
secure_args=(
  --set 'auth.tokens[0].name=edge'
  --set 'auth.tokens[0].tenants[0]=checkout'
  --set 'auth.tokens[0].tenants[1]=payments'
  --set 'auth.tokens[0].secretKeyRef.name=tokens-SENTINEL-SECRET-NAME'
  --set 'auth.tokens[0].secretKeyRef.key=edge-SENTINEL-SECRET-KEY'
  --set 'auth.tokens[1].name=ops'
  --set 'auth.tokens[1].tenants[0]=*'
  --set 'auth.tokens[1].secretKeyRef.name=tokens-SENTINEL-SECRET-NAME'
  --set 'auth.tokens[1].secretKeyRef.key=ops-SENTINEL-SECRET-KEY'
  --set auth.oidc.enabled=true
  --set auth.oidc.issuer=https://dex.example.com
  --set auth.oidc.audience=ourios
  --set auth.oidc.groupsClaim=groups
  --set auth.openfga.enabled=true
  --set auth.openfga.apiUrl=http://openfga:8080
  --set auth.openfga.storeId=01STORE
  --set auth.openfga.apiToken.secretKeyRef.name=fga-SENTINEL-SECRET-NAME
  --set auth.openfga.apiToken.secretKeyRef.key=fga-SENTINEL-SECRET-KEY
  --set receiver.tls.grpc.existingSecret=rx-tls
  --set receiver.tls.grpc.clientCA.existingSecret=rx-ca
  --set-string receiver.tls.grpc.minVersion=1.3
  --set receiver.tls.grpc.reloadIntervalSecs=60
  --set receiver.tls.http.existingSecret=rx-tls
  --set querier.tls.http.existingSecret=q-tls
  --set querier.tls.http.clientCA.existingSecret=q-tls
  --set querier.mcp.enabled=true
)

check "auth on: tokens are \${env:} references bound to their tenants" \
  'tokens:
- name: "edge"
token: "${env:OURIOS_AUTH_TOKEN_0}"
tenants:
- "checkout"
- "payments"
- name: "ops"
token: "${env:OURIOS_AUTH_TOKEN_1}"
tenants:
- "*"' \
  "$(role_config receiver "${secure_args[@]}" \
      | sed -n '/^  tokens:/,/^  oidc:/p' | sed '$d' | sed 's/^ *//')"
check "auth on: oidc and openfga render, tenant_claim optional under openfga" \
  'oidc:
issuer: "https://dex.example.com"
audience: "ourios"
groups_claim: "groups"
openfga:
api_url: "http://openfga:8080"
store_id: "01STORE"
api_token: "${env:OURIOS_OPENFGA_API_TOKEN}"' \
  "$(role_config querier "${secure_args[@]}" \
      | sed -n '/^  oidc:/,/^querier:/p' | sed '$d' | sed 's/^ *//')"
check "auth on: the compactor config carries no auth section" "" \
  "$(role_config compactor "${secure_args[@]}" | grep '^auth:' || true)"
check "auth on: token env comes from secretKeyRef, receiver" \
  "OURIOS_AUTH_TOKEN_0 tokens-SENTINEL-SECRET-NAME/edge-SENTINEL-SECRET-KEY
OURIOS_AUTH_TOKEN_1 tokens-SENTINEL-SECRET-NAME/ops-SENTINEL-SECRET-KEY
OURIOS_OPENFGA_API_TOKEN fga-SENTINEL-SECRET-NAME/fga-SENTINEL-SECRET-KEY" \
  "$(helm template t "$CHART" --show-only templates/receiver-statefulset.yaml "${secure_args[@]}" \
      | sed -n '/^ *- name: OURIOS_/{N;N;N;N;s/^ *- name: \([A-Z0-9_]*\)\n *valueFrom:\n *secretKeyRef:\n *name: "\([^"]*\)"\n *key: "\([^"]*\)"$/\1 \2\/\3/p;}')"
check "auth on: the querier gets the same secret env" "3" \
  "$(helm template t "$CHART" --show-only templates/querier-deployment.yaml "${secure_args[@]}" \
      | grep -c 'name: OURIOS_\(AUTH_TOKEN_[0-9]\|OPENFGA_API_TOKEN\)$')"
check "auth on: the compactor gets no secret env" "0" \
  "$(helm template t "$CHART" --show-only templates/compactor-deployment.yaml "${secure_args[@]}" \
      | grep -c 'OURIOS_AUTH_TOKEN\|OURIOS_OPENFGA' || true)"

# The security posture: no secret material in any ConfigMap. Every
# token-bearing leaf is an ${env:} reference, the Secret coordinates (the
# sentinels) stay in the pod spec, and the chart renders no Secret object.
all_configmaps="$(helm template t "$CHART" "${secure_args[@]}" \
  | awk '/^---/{cm=0} /^kind: ConfigMap/{cm=1} cm')"
check "no secret coordinates in any rendered ConfigMap" "" \
  "$(printf '%s' "$all_configmaps" | grep 'SENTINEL' || true)"
check "every token leaf in the ConfigMap is an \${env:} reference" "" \
  "$(printf '%s' "$all_configmaps" | grep -E '^ *(token|api_token):' \
      | grep -v -E ': "\$\{env:[A-Z0-9_]+\}"$' || true)"
check "the chart renders no Secret object" "" \
  "$(helm template t "$CHART" "${secure_args[@]}" | grep '^kind: Secret' || true)"
check_fails "an inline token value is refused" "auth.tokens[0].token is not accepted" \
  --set 'auth.tokens[0].name=edge' --set 'auth.tokens[0].tenants[0]=a' \
  --set 'auth.tokens[0].token=SENTINEL-INLINE-TOKEN'
check "the refused inline token never reaches the output" "" \
  "$(helm template t "$CHART" --set 'auth.tokens[0].name=edge' \
      --set 'auth.tokens[0].tenants[0]=a' \
      --set 'auth.tokens[0].token=SENTINEL-INLINE-TOKEN' 2>&1 \
      | grep 'SENTINEL-INLINE-TOKEN' || true)"
check_fails "a token without a secretKeyRef is refused" "secretKeyRef.name and .key are required" \
  --set 'auth.tokens[0].name=edge' --set 'auth.tokens[0].tenants[0]=a'
check_fails "a token without tenants is refused" "must list at least one tenant" \
  --set 'auth.tokens[0].name=edge' --set 'auth.tokens[0].secretKeyRef.name=s' \
  --set 'auth.tokens[0].secretKeyRef.key=k'
check_fails "openfga alone is refused (it authenticates nothing)" "auth.openfga.enabled needs" \
  --set auth.openfga.enabled=true --set auth.openfga.apiUrl=http://f --set auth.openfga.storeId=s
check_fails "oidc without openfga requires tenantClaim" "auth.oidc.tenantClaim is required" \
  --set auth.oidc.enabled=true --set auth.oidc.issuer=https://i --set auth.oidc.audience=a

check "TLS + mTLS on: listener blocks point at the Secret mounts" \
  'grpc_tls:
cert_file: "/etc/ourios-tls/grpc/tls.crt"
key_file: "/etc/ourios-tls/grpc/tls.key"
client_ca_file: "/etc/ourios-tls/grpc-client-ca/ca.crt"
min_version: "1.3"
reload_interval_secs: 60
http_tls:
cert_file: "/etc/ourios-tls/http/tls.crt"
key_file: "/etc/ourios-tls/http/tls.key"' \
  "$(role_config receiver "${secure_args[@]}" \
      | sed -n '/^  grpc_tls:/,/^compaction:/p' | sed '$d' | sed 's/^ *//')"
check "TLS + mTLS on: querier http_tls with a client CA" \
  'http_tls:
cert_file: "/etc/ourios-tls/http/tls.crt"
key_file: "/etc/ourios-tls/http/tls.key"
client_ca_file: "/etc/ourios-tls/http-client-ca/ca.crt"' \
  "$(role_config querier "${secure_args[@]}" \
      | sed -n '/^  http_tls:/,/^compaction:/p' | sed '$d' | sed 's/^ *//')"
check "TLS on: Secrets mount read-only, outside the ConfigMap mount" \
  "tls-grpc /etc/ourios-tls/grpc true
tls-grpc-client-ca /etc/ourios-tls/grpc-client-ca true
tls-http /etc/ourios-tls/http true" \
  "$(helm template t "$CHART" --show-only templates/receiver-statefulset.yaml "${secure_args[@]}" \
      | sed -n '/^ *- name: tls-/{N;N;s/^ *- name: \([a-z-]*\)\n *mountPath: \([^ ]*\)\n *readOnly: \([a-z]*\)$/\1 \2 \3/p;}')"
check "TLS on: volumes name the referenced Secrets" \
  "tls-http q-tls
tls-http-client-ca q-tls" \
  "$(helm template t "$CHART" --show-only templates/querier-deployment.yaml "${secure_args[@]}" \
      | sed -n '/^ *- name: tls-/{N;N;s/^ *- name: \([a-z-]*\)\n *secret:\n *secretName: "\([^"]*\)"$/\1 \2/p;}')"
check_fails "a client CA without the listener certificate is refused" \
  "querier.tls.http.clientCA.existingSecret needs" \
  --set querier.tls.http.clientCA.existingSecret=ca
check_fails "an unknown TLS minVersion is refused" "minVersion must be" \
  --set receiver.tls.http.existingSecret=t --set-string receiver.tls.http.minVersion=1.1

check "MCP on: querier.mcp.enabled renders" \
  "mcp:
enabled: true" \
  "$(role_config querier --set querier.mcp.enabled=true \
      | sed -n '/^  mcp:/,/^  [a-z_]*:$/p' | sed 's/^ *//' | head -2)"
check "MCP off by default" "" "$(role_config querier | grep 'mcp:' || true)"

# TLS-only settings without the listener's certificate would leave it on
# plaintext while looking configured: refuse them on every listener.
for listener in receiver.tls.grpc receiver.tls.http querier.tls.http; do
  check_fails "$listener.minVersion without existingSecret is refused" \
    "$listener.minVersion needs $listener.existingSecret" \
    --set-string "$listener.minVersion=1.3"
  check_fails "$listener.reloadIntervalSecs without existingSecret is refused" \
    "$listener.reloadIntervalSecs needs $listener.existingSecret" \
    --set "$listener.reloadIntervalSecs=60"
done

# Explicit invalid values must fail the render, typed zeros included: the
# empty-value shortcuts (`default`, `with`) would otherwise drop them.
check_fails "a numeric minVersion 0 is refused, not dropped" "minVersion must be" \
  --set receiver.tls.http.existingSecret=t --set receiver.tls.http.minVersion=0
check_fails "reloadIntervalSecs 0 is refused, not dropped" \
  "reloadIntervalSecs must be a positive integer" \
  --set querier.tls.http.existingSecret=t --set querier.tls.http.reloadIntervalSecs=0
check_fails "a non-integer reloadIntervalSecs is refused" \
  "reloadIntervalSecs must be a positive integer" \
  --set querier.tls.http.existingSecret=t --set-string querier.tls.http.reloadIntervalSecs=1m
fga_args=(
  --set 'auth.tokens[0].name=e' --set 'auth.tokens[0].tenants[0]=a'
  --set 'auth.tokens[0].secretKeyRef.name=s' --set 'auth.tokens[0].secretKeyRef.key=k'
  --set auth.openfga.enabled=true --set auth.openfga.apiUrl=http://f
  --set auth.openfga.storeId=s
)
check_fails "an OpenFGA apiToken secretKeyRef with a key but no name is refused" \
  "needs both name and key" "${fga_args[@]}" --set auth.openfga.apiToken.secretKeyRef.key=k
check_fails "an OpenFGA apiToken secretKeyRef with a name but no key is refused" \
  "needs both name and key" "${fga_args[@]}" --set auth.openfga.apiToken.secretKeyRef.name=n
check "OpenFGA without an apiToken renders no api_token" "" \
  "$(role_config querier "${fga_args[@]}" | grep 'api_token' || true)"
check_fails "a reserved token env name in global extraEnv is refused" \
  "extraEnv sets OURIOS_AUTH_TOKEN_0" \
  "${fga_args[@]}" --set 'extraEnv[0].name=OURIOS_AUTH_TOKEN_0' --set 'extraEnv[0].value=x'
check_fails "a reserved token env name in a role's extraEnv is refused" \
  "querier.extraEnv sets OURIOS_OPENFGA_API_TOKEN" \
  --set 'querier.extraEnv[0].name=OURIOS_OPENFGA_API_TOKEN' --set 'querier.extraEnv[0].value=x'

# NOTES.txt is not part of `helm template`; a client-only dry-run renders it
# without a cluster.
install_notes() {
  helm install --dry-run=client -n demo t "$CHART" "$@" | sed -n '/^NOTES:/,$p'
}
check "NOTES: auth off warns about open mode" "WARNING: authentication is OFF (RFC 0026 open mode). Any client that can" \
  "$(install_notes | grep 'WARNING: authentication is OFF')"
check "NOTES: querier TLS gives a CA- and name-aware curl" \
  "--cacert ca.crt --resolve t-ourios-querier.demo.svc:4319:127.0.0.1 \\
--data 'template_id == 0' https://t-ourios-querier.demo.svc:4319/v1/query" \
  "$(install_notes --set querier.tls.http.existingSecret=q \
      | grep -E -e '--cacert|--cert|https://' | sed 's/^ *//')"
check "NOTES: querier mTLS adds the client certificate" \
  "--cacert ca.crt --resolve t-ourios-querier.demo.svc:4319:127.0.0.1 \\
--cert client.crt --key client.key \\
--data 'template_id == 0' https://t-ourios-querier.demo.svc:4319/v1/query" \
  "$(install_notes --set querier.tls.http.existingSecret=q \
      --set querier.tls.http.clientCA.existingSecret=q \
      | grep -E -e '--cacert|--cert|https://' | sed 's/^ *//')"

# `helm upgrade --reuse-values` from a release before these keys existed
# carries no auth / tls / mcp maps at all (cf. #644): the render must not
# nil-pointer and must stay open mode.
check "upgrade path: auth, tls and mcp maps absent" "" \
  "$(role_config querier --set auth=null --set receiver.tls=null \
      --set querier.tls=null --set querier.mcp=null \
      | grep -E '^auth:|_tls:|mcp:' || true)"

# A pre-0.5 release upgraded with --reuse-values has none of the new keys,
# so values.yaml defaults (clientCA.key: ca.crt) never merge in: turning on
# mTLS with only the two existingSecret names must still render.
check "upgrade path: mTLS with only existingSecret names takes the ca.crt default" \
  'client_ca_file: "/etc/ourios-tls/http-client-ca/ca.crt"' \
  "$(role_config querier --set auth=null --set receiver.tls=null --set querier.mcp=null \
      --set querier.tls.http.clientCA.key=null \
      --set querier.tls.http.minVersion=null \
      --set querier.tls.http.reloadIntervalSecs=null \
      --set querier.tls.http.existingSecret=q-tls \
      --set querier.tls.http.clientCA.existingSecret=q-ca \
      | grep 'client_ca_file' | sed 's/^ *//')"

# A YAML 0 or false where a Secret name or key belongs is a typo, not
# "unset": it must fail rather than silently leave TLS or a token off.
check_fails "existingSecret: 0 is refused, not read as plaintext" \
  "querier.tls.http.existingSecret must be a Secret name or key" \
  --set querier.tls.http.existingSecret=0
check_fails "existingSecret: false is refused, not read as plaintext" \
  "receiver.tls.grpc.existingSecret must be a Secret name or key" \
  --set receiver.tls.grpc.existingSecret=false
check_fails "clientCA.existingSecret: false is refused, not read as no mTLS" \
  "receiver.tls.http.clientCA.existingSecret must be a Secret name or key" \
  --set receiver.tls.http.existingSecret=t --set receiver.tls.http.clientCA.existingSecret=false
check_fails "a token secretKeyRef.name of 0 is refused" \
  "auth.tokens[0].secretKeyRef.name must be a Secret name or key" \
  --set 'auth.tokens[0].name=e' --set 'auth.tokens[0].tenants[0]=a' \
  --set 'auth.tokens[0].secretKeyRef.name=0' --set 'auth.tokens[0].secretKeyRef.key=k'
check_fails "an OpenFGA apiToken key of false is refused" \
  "auth.openfga.apiToken.secretKeyRef.key must be a Secret name or key" \
  "${fga_args[@]}" --set auth.openfga.apiToken.secretKeyRef.name=n \
  --set auth.openfga.apiToken.secretKeyRef.key=false

# Boolean switches take real booleans only: a quoted "false" is a non-empty
# string, which a template reads as true, so it would turn the surface ON.
for flag in querier.mcp.enabled auth.oidc.enabled auth.openfga.enabled; do
  for word in false true; do
    check_fails "$flag: the string \"$word\" is refused" \
      "$flag must be a boolean (true or false, unquoted)" \
      "${fga_args[@]}" --set auth.openfga.enabled=false --set-string "$flag=$word"
  done
done
check "a real querier.mcp.enabled=false renders no mcp section" "" \
  "$(role_config querier --set querier.mcp.enabled=false | grep 'mcp:' || true)"
check "a real auth.oidc.enabled=false renders no oidc half" "" \
  "$(role_config querier "${fga_args[@]}" --set auth.openfga.enabled=false \
      --set auth.oidc.enabled=false | grep 'oidc:' || true)"
check "a real auth.openfga.enabled=false renders no openfga half" "" \
  "$(role_config querier "${fga_args[@]}" --set auth.openfga.enabled=false \
      | grep 'openfga:' || true)"
check "a real auth.oidc.enabled=true renders the oidc half" "oidc:" \
  "$(role_config querier --set auth.oidc.enabled=true --set auth.oidc.issuer=https://i \
      --set auth.oidc.audience=a --set auth.oidc.tenantClaim=t | grep -o '^  oidc:' | sed 's/^ *//')"
check_fails "auth.tokens that is not a list is refused" "auth.tokens must be a list" \
  --set-string auth.tokens=edge
check_fails "a token whose tenants is not a list is refused" "must list at least one tenant" \
  --set 'auth.tokens[0].name=e' --set-string 'auth.tokens[0].tenants=a' \
  --set 'auth.tokens[0].secretKeyRef.name=s' --set 'auth.tokens[0].secretKeyRef.key=k'

# --- promoted attributes, visibility, miner, encode workers -----------------

promoted_args=(
  --set 'storage.promotedAttributes.resource[0]=k8s.namespace.name'
  --set 'storage.promotedAttributes.log[0]=gen_ai.conversation.id'
  --set 'storage.promotedAttributes.log[1].key=http.response.status_code'
  --set 'storage.promotedAttributes.log[1].type=i64'
)
# Every role reads the promoted set: the receiver writes the columns, the
# compactor rewrites them and the querier prunes on them.
for role in receiver querier compactor; do
  check "promotedAttributes render into the $role config" \
    'promoted_attributes:
resource:
- "k8s.namespace.name"
log:
- "gen_ai.conversation.id"
- key: "http.response.status_code"
type: "i64"' \
    "$(role_config "$role" "${promoted_args[@]}" \
        | sed -n '/^  promoted_attributes:/,/^[a-z]/p' | sed '$d' | sed 's/^ *//')"
done
check_fails "an unknown promotedAttributes scope fails render" \
  "storage.promotedAttributes.resources: unknown scope" \
  --set 'storage.promotedAttributes.resources[0]=k8s.namespace.name'
check "promotedAttributes with only one list renders only that list" \
  'promoted_attributes:
log:
- "user.hash"' \
  "$(role_config querier --set 'storage.promotedAttributes.log[0]=user.hash' \
      | sed -n '/^  promoted_attributes:/,/^[a-z]/p' | sed '$d' | sed 's/^ *//')"
check "upgrade path: promotedAttributes map absent" "" \
  "$(role_config receiver --set storage.promotedAttributes=null | grep 'promoted_attributes' || true)"
check_fails "a promoted entry with an unknown field is refused" \
  "storage.promotedAttributes.log[0] has an unknown field \"class\"" \
  --set 'storage.promotedAttributes.log[0].key=a' --set 'storage.promotedAttributes.log[0].class=i64'
check_fails "a promoted entry map without a key is refused" \
  "storage.promotedAttributes.log[0].key is required" \
  --set 'storage.promotedAttributes.log[0].type=i64'
check_fails "a promoted list that is not a list is refused" \
  "storage.promotedAttributes.resource must be a list" \
  --set-string storage.promotedAttributes.resource=k8s.namespace.name

vis_args=(
  "${fga_args[@]}"
  --set 'auth.openfga.visibility.objects[0].type=conversation'
  --set 'auth.openfga.visibility.objects[0].column=attr.gen_ai.conversation.id'
  --set 'auth.openfga.visibility.identities.userColumns[0]=attr.user.hash'
  --set auth.openfga.visibility.selfPrincipalColumn=attr.user.hash
  --set 'auth.openfga.visibility.contentColumns[0]=body'
  --set auth.openfga.visibility.maxObjects=500
  --set auth.openfga.visibility.listTimeoutMs=1000
)
check "openfga visibility renders under auth.openfga" \
  'visibility:
objects:
- type: "conversation"
column: "attr.gen_ai.conversation.id"
identities:
user_columns:
- "attr.user.hash"
self_principal_column: "attr.user.hash"
content_columns:
- "body"
list_timeout_ms: 1000
max_objects: 500' \
  "$(role_config querier "${vis_args[@]}" \
      | sed -n '/^    visibility:/,/^[a-z]/p' | sed '$d' | sed 's/^ *//')"
check "openfga visibility is absent by default" "" \
  "$(role_config querier "${fga_args[@]}" | grep 'visibility:' || true)"
check "a bound visibility object gives the compactor the auth section" \
  "$(role_config receiver "${vis_args[@]}" | sed -n '/^auth:/,/^receiver:/p' | sed '$d')" \
  "$(role_config compactor "${vis_args[@]}" | sed -n '/^auth:/,/^compaction:/p' | sed '$d')"
check "a bound visibility object gives the compactor the secret env" \
  "OURIOS_AUTH_TOKEN_0 s/k" \
  "$(helm template t "$CHART" --show-only templates/compactor-deployment.yaml "${vis_args[@]}" \
      | sed -n '/^ *- name: OURIOS_/{N;N;N;N;s/^ *- name: \([A-Z0-9_]*\)\n *valueFrom:\n *secretKeyRef:\n *name: "\([^"]*\)"\n *key: "\([^"]*\)"$/\1 \2\/\3/p;}')"
check "visibility without a bound object leaves the compactor without auth" "" \
  "$(role_config compactor "${fga_args[@]}" \
      --set auth.openfga.visibility.maxObjects=500 | grep '^auth:' || true)"
check "visibility objects with openfga disabled leave the compactor without auth" "" \
  "$(role_config compactor "${vis_args[@]}" --set auth.openfga.enabled=false | grep '^auth:' || true)"
check "upgrade path: visibility map absent" "" \
  "$(role_config querier "${fga_args[@]}" --set auth.openfga.visibility=null \
      | grep 'visibility:' || true)"
check_fails "a visibility object without a column is refused" \
  "auth.openfga.visibility.objects[0].column is required" \
  "${fga_args[@]}" --set 'auth.openfga.visibility.objects[0].type=conversation'
check_fails "a non-integer visibility listTimeoutMs is refused" \
  "auth.openfga.visibility.listTimeoutMs must be a positive integer" \
  "${fga_args[@]}" --set-string auth.openfga.visibility.listTimeoutMs=2s

check "miner dial renders into the receiver config only" \
  'miner:
upstream_templates: "observe"
upstream_template_byte_limit: 4096
upstream_association_limit: 0' \
  "$(role_config receiver --set miner.upstreamTemplates=observe \
      --set miner.upstreamTemplateByteLimit=4096 --set miner.upstreamAssociationLimit=0 \
      | sed -n '/^miner:/,/^receiver:/p' | sed '$d' | sed 's/^ *//')"
check "miner dial stays off the querier and compactor configs" "" \
  "$(for role in querier compactor; do
       role_config "$role" --set miner.upstreamTemplates=adopt | grep '^miner:' || true
     done)"
check "miner dial is absent by default" "" \
  "$(role_config receiver | grep '^miner:' || true)"
check "upgrade path: miner map absent" "" \
  "$(role_config receiver --set miner=null | grep '^miner:' || true)"
check_fails "an unknown miner.upstreamTemplates mode is refused" \
  "miner.upstreamTemplates must be \"ignore\", \"observe\" or \"adopt\"" \
  --set miner.upstreamTemplates=keep
check_fails "a non-integer miner byte limit is refused" \
  "miner.upstreamTemplateByteLimit must be a non-negative integer" \
  --set-string miner.upstreamTemplateByteLimit=8k

check "receiver.encodeWorkers renders" "encode_workers: 4" \
  "$(role_config receiver --set receiver.encodeWorkers=4 | grep -o 'encode_workers: 4')"
check "receiver.encodeWorkers is absent by default" "" \
  "$(role_config receiver | grep 'encode_workers' || true)"
check_fails "receiver.encodeWorkers 0 is refused" \
  "receiver.encodeWorkers must be a positive integer" --set receiver.encodeWorkers=0

check "helm test: an authenticated querier is probed over TCP, not an anonymous query" \
  "nc -z -w5 t-ourios-querier 4319" \
  "$(helm template t "$CHART" --show-only templates/tests/test-connection.yaml "${secure_args[@]}" \
      | grep -o 'nc -z -w5 t-ourios-querier 4319')"

# --- RFC0009.24: at most one active compactor through a rollout --------------

compactor_rollout() {
  helm template t "$CHART" --show-only templates/compactor-deployment.yaml "$@" \
    | sed -n -e 's/^  replicas: \([0-9]*\)$/replicas=\1/p' \
             -e '/^  strategy:$/{n;s/^    type: \([A-Za-z]*\)$/strategy=\1/p;}'
}
check "RFC0009.24: compactor is one replica with the Recreate strategy" \
  "$(printf 'replicas=1\nstrategy=Recreate')" "$(compactor_rollout)"
check "RFC0009.24: role overrides keep one replica and Recreate" \
  "$(printf 'replicas=1\nstrategy=Recreate')" \
  "$(compactor_rollout --set compactor.intervalSecs=60 \
      --set 'compactor.extraEnv[0].name=X' --set 'compactor.extraEnv[0].value=y' \
      --set 'compactor.podLabels.a=b')"

# --- RFC0065.17: the replicated WAL's shape ---------------------------------

# The namespace is pinned: `helm template` otherwise takes the current kube
# context's, so the peers' names would depend on the machine.
replicated_args=(
  --namespace default
  --set storage.backend=s3 --set storage.s3.bucket=b
  --set receiver.replicas=3
  --set receiver.wal.backend=replicated
  --set receiver.wal.replicated.tls.existingSecret=peer-tls
  --set receiver.wal.replicated.tls.clientCA.existingSecret=peer-ca
  --set 'receiver.wal.replicated.tailClients[0]=spiffe://cluster/querier'
)
replicated_leaf() {
  role_config receiver "${replicated_args[@]}" "${@:2}" \
    | sed -n "s/^      $1: //p"
}
check "RFC0065.17: the three receivers on the headless Service are the peers" \
  "t-ourios-receiver-0=t-ourios-receiver-0.t-ourios-receiver-headless.default.svc.cluster.local:4320,t-ourios-receiver-1=t-ourios-receiver-1.t-ourios-receiver-headless.default.svc.cluster.local:4320,t-ourios-receiver-2=t-ourios-receiver-2.t-ourios-receiver-headless.default.svc.cluster.local:4320" \
  "$(replicated_leaf peers | tr -d '"')"
check "RFC0065.17: node_id is the pod name" '${env:POD_NAME}' \
  "$(replicated_leaf node_id | tr -d '"')"
check "RFC0065.17: the tail pool is its own StatefulSet's pods" \
  "t-ourios-wal-tail-0=t-ourios-wal-tail-0.t-ourios-wal-tail-headless.default.svc.cluster.local:4320" \
  "$(replicated_leaf tail_peers | tr -d '"')"
check "RFC0065.17: peer names follow the release namespace and cluster domain" \
  "t-ourios-wal-tail-0=t-ourios-wal-tail-0.t-ourios-wal-tail-headless.logs.svc.k8s.example:4320" \
  "$(replicated_leaf tail_peers --namespace logs --set receiver.wal.replicated.clusterDomain=k8s.example | tr -d '"')"
check "RFC0065.17: tail_clients are the querier identities" \
  "spiffe://cluster/querier" "$(replicated_leaf tail_clients | tr -d '"')"
check "RFC0065.37: no erase_clients by default, so Erase admits no one" \
  "" "$(replicated_leaf erase_clients)"
check "RFC0065.37: erase_clients are the compactor identities" \
  "spiffe://cluster/compactor-a,spiffe://cluster/compactor-b" \
  "$(replicated_leaf erase_clients \
       --set 'receiver.wal.replicated.eraseClients[0]=spiffe://cluster/compactor-a' \
       --set 'receiver.wal.replicated.eraseClients[1]=spiffe://cluster/compactor-b' | tr -d '"')"
compaction_wal_leaf() {
  role_config compactor "${replicated_args[@]}" "${@:2}" \
    | sed -n "s/^ *$1: //p"
}
check "RFC0065 §3.8: no compaction.wal without the compactor's certificate" \
  "" "$(role_config compactor "${replicated_args[@]}" | grep -c '^  wal:' | grep -v '^0$')"
check "RFC0065 §3.8: compaction.wal.peers are the voters" \
  "$(replicated_leaf peers)" \
  "$(compaction_wal_leaf peers --set compactor.wal.tls.existingSecret=compactor-tls)"
check "RFC0065 §3.8: the compactor's CA is the replicas' client CA" \
  '"/etc/ourios-tls/replication-client-ca/ca.crt"' \
  "$(compaction_wal_leaf client_ca_file --set compactor.wal.tls.existingSecret=compactor-tls)"
check "RFC0065.37: the compactor mounts its certificate and the client CA" \
  "compactor-tls peer-ca " \
  "$(helm template t "$CHART" --show-only templates/compactor-deployment.yaml "${replicated_args[@]}" \
       --set compactor.wal.tls.existingSecret=compactor-tls \
     | sed -n 's/^ *secretName: "\(.*\)"$/\1/p' | tr '\n' ' ')"
compactor_mounts() {
  helm template t "$CHART" --show-only templates/compactor-deployment.yaml "${replicated_args[@]}" \
    --set compactor.wal.tls.existingSecret=compactor-tls \
    | sed -n '/^ *volumeMounts:/,/^ *volumes:/p' | grep -A2 "name: tls-" \
    | sed -nE 's/^ *(- name|mountPath|readOnly): *//p' | tr '\n' ' '
}
check "RFC0065 §3.8: the compactor mounts both secrets read-only where its config names them" \
  "tls-compaction-wal /etc/ourios-tls/compaction-wal true tls-replication-client-ca /etc/ourios-tls/replication-client-ca true " \
  "$(compactor_mounts)"
check_fails "RFC0065 §3.8: a non-string compactor.wal.tls.existingSecret is refused" \
  "compactor.wal.tls.existingSecret must be a Secret name" \
  "${replicated_args[@]}" --set compactor.wal.tls.existingSecret=false
check_fails "RFC0065 §3.8: compactor.wal with the local WAL is refused" \
  "receiver.wal.backend is not replicated" \
  --set compactor.wal.tls.existingSecret=compactor-tls
check "RFC0065.17: scaling the tail pool changes tail_peers only (B24)" \
  "$(replicated_leaf peers)" "$(replicated_leaf peers --set walTail.replicas=2)"
check "RFC0065.17: and tail_peers names every tail replica once scaled" \
  "t-ourios-wal-tail-0=t-ourios-wal-tail-0.t-ourios-wal-tail-headless.default.svc.cluster.local:4320,t-ourios-wal-tail-1=t-ourios-wal-tail-1.t-ourios-wal-tail-headless.default.svc.cluster.local:4320" \
  "$(replicated_leaf tail_peers --set walTail.replicas=2 | tr -d '"')"

pod_name_env() {
  helm template t "$CHART" --show-only "templates/$1" "${replicated_args[@]}" \
    | sed -n '/- name: POD_NAME$/{n;n;n;s/^ *fieldPath: //p;}'
}
check "RFC0065.17: receiver pods get POD_NAME from their name" \
  "metadata.name" "$(pod_name_env receiver-statefulset.yaml)"
check "RFC0065.17: tail pods get POD_NAME from their name" \
  "metadata.name" "$(pod_name_env wal-tail-statefulset.yaml)"

service_ports() {
  helm template t "$CHART" --show-only templates/services.yaml "${replicated_args[@]}" \
    | sed -n "/^  name: t-ourios-$1$/,/^---/p" | sed -n 's/^ *- name: //p' | tr '\n' ' '
}
check "RFC0065.17: the peer port is on the receiver's headless Service" \
  "otlp-grpc otlp-http replication " "$(service_ports receiver-headless)"
check "RFC0065.17: the peer port is absent from the public Service" \
  "otlp-grpc otlp-http " "$(service_ports receiver)"
check "RFC0065.17: the tail pool's headless Service carries the peer port" \
  "replication " "$(service_ports wal-tail-headless)"
not_ready_published() {
  local service="$1"; shift
  helm template t "$CHART" --show-only templates/services.yaml "$@" \
    | sed -n "/^  name: t-ourios-$service$/,/^---/p" | sed -n 's/^ *publishNotReadyAddresses: //p'
}
check "RFC0065.17: peers resolve before they are ready, voters" \
  "true" "$(not_ready_published receiver-headless "${replicated_args[@]}")"
check "RFC0065.17: peers resolve before they are ready, tail replicas" \
  "true" "$(not_ready_published wal-tail-headless "${replicated_args[@]}")"
check "the local backend keeps the headless Service's default" "" \
  "$(not_ready_published receiver-headless)"
check "RFC0065.17: the local backend renders no peer port" \
  "otlp-grpc otlp-http " \
  "$(helm template t "$CHART" --show-only templates/services.yaml \
      | sed -n '/^  name: t-ourios-receiver-headless$/,/^---/p' | sed -n 's/^ *- name: //p' | tr '\n' ' ')"

peer_tls_volumes() {
  helm template t "$CHART" --show-only "templates/$1" "${replicated_args[@]}" \
    | sed -n '/- name: tls-replication/{n;n;s/^ *secretName: //p;}' | tr -d '"' | tr '\n' ' '
}
check "RFC0065.17: the peer TLS secret and client CA are mounted on the voters" \
  "peer-tls peer-ca " "$(peer_tls_volumes receiver-statefulset.yaml)"
check "RFC0065.17: and on the tail replicas" \
  "peer-tls peer-ca " "$(peer_tls_volumes wal-tail-statefulset.yaml)"
# Where each peer TLS volume is mounted: a volume no container mounts would
# pass the volume check above but leave the certificate unread.
peer_tls_mounts() {
  helm template t "$CHART" --show-only "templates/$1" "${replicated_args[@]}" \
    | sed -n '/^ *- name: tls-replication/{N;s/^ *- name: \(.*\)\n *mountPath: \(.*\)$/\1=\2/p;}' \
    | tr '\n' ' '
}
peer_tls_mounted="tls-replication=/etc/ourios-tls/replication tls-replication-client-ca=/etc/ourios-tls/replication-client-ca "
check "RFC0065.17: the voters mount the peer TLS volumes" \
  "$peer_tls_mounted" "$(peer_tls_mounts receiver-statefulset.yaml)"
check "RFC0065.17: and the tail replicas mount them" \
  "$peer_tls_mounted" "$(peer_tls_mounts wal-tail-statefulset.yaml)"
check "RFC0065.17: the config reads the mounted peer certificate" \
  "/etc/ourios-tls/replication/tls.crt" \
  "$(role_config receiver "${replicated_args[@]}" | sed -n 's/^        cert_file: //p' | tr -d '"')"
check "the local backend renders no tail StatefulSet" "" \
  "$(helm template t "$CHART" | grep 'name: t-ourios-wal-tail' || true)"

# The replicated receiver config, pinned: the server-side test
# rfc0065_17_the_chart_renders_the_replicated_shape resolves it as each pod
# would. Regenerated with UPDATE_GOLDEN=1, as the default render is.
REPLICATED_GOLDEN="$(dirname "${BASH_SOURCE[0]}")/testdata/replicated-config.yaml"
check_golden "$REPLICATED_GOLDEN" role_config receiver "${replicated_args[@]}"
# And the compactor's, with its erasure-entry certificate: the server-side
# test the_charts_compactor_proposes_to_the_voters resolves it.
COMPACTOR_GOLDEN="$(dirname "${BASH_SOURCE[0]}")/testdata/compactor-wal-config.yaml"
check_golden "$COMPACTOR_GOLDEN" role_config compactor "${replicated_args[@]}" \
  --set compactor.wal.tls.existingSecret=compactor-tls

check_fails "RFC0065.17: the replicated backend needs the S3 store" \
  "receiver.wal.backend replicated needs storage.backend s3" \
  "${replicated_args[@]}" --set storage.backend=local
check_fails "RFC0065.17: the replicated backend needs the peer certificate" \
  "receiver.wal.replicated.tls.existingSecret" \
  "${replicated_args[@]}" --set receiver.wal.replicated.tls.existingSecret=
check_fails "RFC0065.17: the replicated backend needs the client CA" \
  "receiver.wal.replicated.tls.clientCA.existingSecret" \
  "${replicated_args[@]}" --set receiver.wal.replicated.tls.clientCA.existingSecret=
check_fails "RFC0065.17: the replicated backend needs the querier identities" \
  "receiver.wal.replicated.tailClients" \
  "${replicated_args[@]}" --set 'receiver.wal.replicated.tailClients=null'
tail_volume() {
  helm template t "$CHART" --show-only templates/wal-tail-statefulset.yaml "${replicated_args[@]}" "$@" \
    | sed -n 's/^ *storage: "\{0,1\}\([^"]*\)"\{0,1\}$/\1/p'
}
check "upgrade path: walTail absent renders the tail pool's defaults" \
  "4Gi" "$(tail_volume --set walTail=null)"
check "upgrade path: walTail.wal absent renders the tail volume's defaults" \
  "4Gi" "$(tail_volume --set walTail.wal=null)"
check_fails "RFC0065.17: an empty tail pool is refused" \
  "walTail.replicas must be a positive integer" \
  "${replicated_args[@]}" --set walTail.replicas=0
check_fails "RFC0065.17: a replication factor other than 3 or 5 is refused" \
  "receiver.wal.replicated.replicationFactor must be 3 or 5" \
  "${replicated_args[@]}" --set receiver.replicas=4 --set receiver.wal.replicated.replicationFactor=4
check "RFC0065.17: a replication factor of 5 renders" '"5"' \
  "$(replicated_leaf replication_factor --set receiver.replicas=5 --set receiver.wal.replicated.replicationFactor=5)"
check_fails "RFC0065.17: zero groups is refused, not rendered as the default" \
  "receiver.wal.replicated.groups must be a positive integer" \
  "${replicated_args[@]}" --set receiver.wal.replicated.groups=0
check "RFC0065.17: unset groups render the default" '"16"' \
  "$(replicated_leaf groups --set receiver.wal.replicated.groups=null)"
check_fails "RFC0065.17: more tail replicas per group than the pool holds is refused" \
  "receiver.wal.replicated.tailReplicas (2) must be at least 1 and at most walTail.replicas (1)" \
  "${replicated_args[@]}" --set receiver.wal.replicated.tailReplicas=2
check "RFC0065.17: tail replicas within the pool render" '"2"' \
  "$(replicated_leaf tail_replicas --set receiver.wal.replicated.tailReplicas=2 --set walTail.replicas=2)"
check_fails "RFC0065.17: extraEnv cannot override the node identity" \
  "POD_NAME, which the replicated WAL reserves" \
  "${replicated_args[@]}" --set 'extraEnv[0].name=POD_NAME' --set 'extraEnv[0].value=collector'
check_fails "RFC0065.17: nor can the receiver's extraEnv" \
  "POD_NAME, which the replicated WAL reserves" \
  "${replicated_args[@]}" --set 'receiver.extraEnv[0].name=POD_NAME' --set 'receiver.extraEnv[0].value=collector'
check_fails "RFC0065.17: fewer receivers than the replication factor is refused" \
  "receiver.replicas (2) is below receiver.wal.replicated.replicationFactor (3)" \
  "${replicated_args[@]}" --set receiver.replicas=2

if ((failures)); then
  printf '\n%d assertion(s) failed\n' "$failures" >&2
  exit 1
fi
printf '\nall render assertions passed\n'
