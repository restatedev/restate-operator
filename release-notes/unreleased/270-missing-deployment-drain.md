# Release Notes for Issue #270: Defend RestateDeployment cleanup against stale or empty `/query` answers

## Bug Fix

### What Changed

The operator no longer scales down or deletes old `RestateDeployment` versions immediately on a single `/query` response that omits their recorded Restate deployment ID:

- **Registered versions never bypass `drainDelaySeconds`:** A version with a recorded `restate.dev/deployment-id` that is omitted from `/query` now enters the normal `restate.dev/remove-version-at` drain lifecycle, with a 30-second floor when stamping a new deadline (for example when `drainDelaySeconds: 0`). While waiting on an unlisted version, the operator re-checks promptly (~15s first check, then halving remaining time up to the 5-minute ceiling) so any transient absence clears its deadline quickly without hammering the admin API on long drains.
- **Multi-snapshot absence confirmation before teardown:** If a registered version's `remove-version-at` deadline has already passed and `/query` omits its ID (whether `/query` returned zero rows or a partial response), teardown is held and retried via normal Kubernetes requeue unless a distinct `/query` response already observed that ID absent at least 10 seconds earlier (within the last 10 minutes). While a deletion holds such a teardown, `.status.deletion` still lists the versions that have in-flight invocations.
- **Stale snapshot detection with bounded backoff:** If `POST /deployments` proves Restate already holds a deployment omitted from `/query` (matching recorded ID or HTTP `200 OK` on a non-overwriting request), the operator emits a `StaleDeploymentUsage` Warning event, invalidates prior absence observations, skips cleanup, and requeues (~10s initially, backing off onto the 30s–5m admin retry curve if staleness persists). If `GET /services` immediately omits a service that registration just discovered (with no service routed elsewhere), the operator retries as `StaleDeploymentUsage` for the initial 30-second window before escalating to `NotLatest`. Healthy steady-state deployments retain `Ready=True` when generation and deployment identity are unchanged; changed generations or new deployment identities report `Ready=Unknown`.
- **Force deletion deregistration:** Under `deletePolicy: force` (or an expired `onTimeout: force`), the operator always sends `DELETE /deployments/{id}?force=true` for recorded deployment IDs (ignoring 404) even if `/query` omitted them, preventing orphaned registrations during force deletion.
- **Reflector lag check & visibility:** Before taking destructive action on an old ReplicaSet or Configuration without a cached `restate.dev/deployment-id` (including during force deletion), the operator verifies against live Kubernetes state and object UID. Active old ReplicaSets found at 0 replicas while `spec.replicas > 0` emit a warning log (automatic scale-up recovery is not part of this change).

### Why This Matters

While a restarting Restate node is still loading its schema (`restatedev/restate#6063`), `/query` can return HTTP 200 with zero rows. Previously, a single empty response caused the operator to scale every old version to zero at once, stranding pinned invocations until scaled back up manually.

### Impact on Users

- **Existing and new deployments:** A version whose Restate deployment was deregistered out of band and has no prior `remove-version-at` annotation now waits `max(drainDelaySeconds, 30)` seconds before its pods are scaled down, instead of scaling down immediately. `deletePolicy: force` and expired `onTimeout: force` still tear down immediately.
- **Query performance:** No changes to the `/query` SQL or its DataFusion execution plan, no extra admin queries unless a registered version is omitted from `/query`, and bounded backoff under persistent staleness.
- **No CRD, status schema, annotation, or Helm changes.** `StaleDeploymentUsage` is a Kubernetes Warning event, condition reason, reconcile-failure metric label, and deletion status message when holding deletion.

### Migration Guidance

None required.

### Related Issues

- Issue #270: Operator scales every old version to zero when the deployment usage query returns an incomplete answer.
- `restatedev/restate#6063`: Admin API answers `/query` with an empty `sys_deployment` while a restarting node is still loading its schema.
