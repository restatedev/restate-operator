#!/usr/bin/env bash
#
# e2e driver for spec.cluster.logReplication (restatedev/restate-operator#195).
#
# Provisions three nodes at log replication 1 and raises them to 2 with an
# invocation in flight. The raise is asserted as Restate's "Growing clusters"
# procedure checks it (https://docs.restate.dev/server/clusters#growing-clusters):
# `restatectl config get` and every log in `restatectl logs list`.
#
# Prerequisites on PATH: kind, kubectl, helm, docker, jq, just, curl.
#
# Usage:
#   e2e/log-replication.sh                 # full run, tears the cluster down at the end
#   KEEP=1 e2e/log-replication.sh          # keep the cluster for inspection
#   SKIP_BUILD=1 e2e/log-replication.sh    # reuse already-loaded images
#   RESTATE_IMAGE=restatedev/restate:1.8.2 e2e/log-replication.sh
#
set -euo pipefail

CLUSTER_NAME="${CLUSTER_NAME:-restate-log-replication-e2e}"
RESTATE_IMAGE="${RESTATE_IMAGE:-restatedev/restate:1.7}"
# Must outlast the raise and the log reconfiguration.
INFLIGHT_SECONDS="${INFLIGHT_SECONDS:-90}"
INGRESS_PORT="${INGRESS_PORT:-18082}"
ADMIN_PORT="${ADMIN_PORT:-19072}"
# shellcheck source=e2e/lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
trap e2e_trap_cleanup EXIT

# ---- Restate-side queries -------------------------------------------------
# Each swallows its own failure, so wait_until treats "failed" as "not yet".
rctl() { kc -n "$RESTATE_NS" exec restate-0 -- restatectl "$@" 2>/dev/null || true; }

# The cluster configuration's log replication, e.g. "{node: 2}".
config_log_replication() {
  rctl config get | sed -n 's/.*Log replication: \({[^}]*}\).*/\1/p' | head -n1
}
config_is() { [[ "$(config_log_replication)" == "{node: $1}" ]]; }

# True once every log's current segment reports {node: N}.
all_logs_at() {
  local rows matching
  rows="$(rctl logs list | grep -E '^ *[0-9]+ ' || true)"
  [[ -n "$rows" ]] || return 1
  matching="$(grep -cF "{node: $1}" <<<"$rows" || true)"
  [[ "$matching" == "$(wc -l <<<"$rows")" ]]
}

greet_answers() {
  curl -sSf --max-time 10 "localhost:${INGRESS_PORT}/Greeter/greet" \
    -H 'content-type: application/json' -d '"probe"' 2>/dev/null | jq -e '.message' >/dev/null
}

dump_diagnostics() {
  echo "${YELLOW}--- diagnostics ---${RST}"
  echo "  ### RestateCluster status"
  rc_json | jq '.status' 2>&1 | sed 's/^/  /' || true
  local cmd
  for cmd in "status" "partitions list" "logs list" "nodes list --extra"; do
    echo "  ### restatectl ${cmd}"
    # shellcheck disable=SC2086 # split the subcommand into words
    rctl ${cmd} | sed 's/^/  /'
  done
  echo "  ### operator logs (tail 80)"
  operator_logs 80 2>&1 | sed 's/^/  /' || true
}

# ---- operator status ------------------------------------------------------
rc_json() { kc get restatecluster restate -o json 2>/dev/null || true; }
observed() { rc_json | jq -r '.status.observed.logReplication // empty'; }
observed_is() { [[ "$(observed)" == "$1" ]]; }

# The API server rejects the manifest or patch; the message names the field.
rejected() {
  local out
  if out="$("$@" 2>&1)"; then return 1; fi
  grep -q logReplication <<<"$out"
}

# ---- setup ----------------------------------------------------------------
require_tools
create_kind_cluster
install_crds
build_and_load_images
deploy_operator

cluster_manifest() {
  cat <<YAML
apiVersion: restate.dev/v1
kind: RestateCluster
metadata:
  name: restate
spec:
  cluster:
    autoProvision: true
    logReplication: $2
  compute:
    replicas: $1
    image: ${RESTATE_IMAGE}
    resources:
      requests: {cpu: 100m, memory: 256Mi}
  storage:
    storageRequestBytes: 1073741824
  config: |
    roles = ["worker", "admin", "log-server", "metadata-server", "http-ingress"]
    auto-provision = false
    default-num-partitions = 4

    [metadata-client]
    addresses = ["http://restate-cluster:5122/"]
YAML
}

# ===========================================================================
step "Scenario: replicas below 2 * logReplication - 1 is rejected"
if rejected kc apply --server-side --dry-run=server -f - < <(cluster_manifest 2 2); then
  pass "the API server rejected 2 replicas at log replication 2"
else
  fail "the API server accepted 2 replicas at log replication 2"
fi

# ===========================================================================
step "Scenario: provision three nodes at log replication 1 (${RESTATE_IMAGE})"
cluster_manifest 3 1 | kc apply --server-side -f - >/dev/null
for i in 0 1 2; do
  wait_until "restate-${i} pod to exist" 180 kc -n "$RESTATE_NS" get pod "restate-${i}" \
    || die "restate-${i} was never created"
  kc -n "$RESTATE_NS" wait --for=condition=Ready "pod/restate-${i}" --timeout=300s \
    || die "restate-${i} did not become ready"
done
port_forward_restate

if wait_until "Restate to report log replication 1" 180 config_is 1 \
   && wait_until "every log at {node: 1}" 180 all_logs_at 1; then
  pass "Restate provisioned at log replication 1, every log at {node: 1}"
else
  fail "Restate reports $(config_log_replication); logs: $(rctl logs list)"
fi
wait_until "observed 1" 120 observed_is 1 \
  && pass "status reports observed 1" \
  || fail "status: observed '$(observed)'"

kc -n "$APP_NS" apply -f - >/dev/null <<YAML
apiVersion: restate.dev/v1beta1
kind: RestateDeployment
metadata:
  name: greeter
spec:
  replicas: 1
  selector:
    matchLabels:
      app: greeter
  restate:
    register:
      cluster: restate
  template:
    metadata:
      labels:
        app: greeter
    spec:
      containers:
        - name: service
          image: ${GREETER_IMAGE}
          imagePullPolicy: Never
          ports:
            - name: h2c
              containerPort: 9080
          resources:
            requests: {cpu: 50m, memory: 64Mi}
YAML
wait_until "Greeter to answer" 240 greet_answers \
  && pass "Greeter answers through the ingress" \
  || die "Greeter never answered; nothing below can be asserted"

# ===========================================================================
step "Scenario: raise to 2 with an invocation in flight"
# A slowGreet held open across the raise; its response proves it completed.
INFLIGHT_FILE="$(mktemp)"
curl -sS --max-time $((INFLIGHT_SECONDS + 120)) "localhost:${INGRESS_PORT}/Greeter/slowGreet" \
  -H 'content-type: application/json' \
  -d "{\"name\":\"inflight\",\"delaySeconds\":${INFLIGHT_SECONDS}}" >"$INFLIGHT_FILE" 2>&1 &
INFLIGHT_PID=$!
sleep 5   # let it reach the server
start=$(date +%s)
kc patch restatecluster restate --type=merge -p '{"spec":{"cluster":{"logReplication":2}}}' >/dev/null
if wait_until "observed 2" 300 observed_is 2 && config_is 2; then
  pass "Restate and status at {node: 2} $(( $(date +%s) - start ))s after the raise"
else
  fail "observed '$(observed)', Restate at $(config_log_replication)"
fi
wait_until "every log at {node: 2}" 300 all_logs_at 2 \
  && pass "every log at {node: 2} $(( $(date +%s) - start ))s after the raise" \
  || fail "logs not all at {node: 2}: $(rctl logs list)"
greet_answers && pass "Greeter answers after the raise" || fail "Greeter does not answer after the raise"
wait "$INFLIGHT_PID" 2>/dev/null || true
jq -e '.message' "$INFLIGHT_FILE" >/dev/null 2>&1 \
  && pass "the invocation in flight across the raise completed" \
  || fail "the invocation in flight did not complete: $(cat "$INFLIGHT_FILE")"

# ===========================================================================
step "Scenario: a decrease is rejected"
if rejected kc patch restatecluster restate --type=merge \
     -p '{"spec":{"cluster":{"logReplication":1}}}' --dry-run=server; then
  pass "the API server rejected lowering log replication to 1"
else
  fail "the API server accepted lowering log replication to 1"
fi

# ===========================================================================
e2e_results
