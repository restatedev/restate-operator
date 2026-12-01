# Release Notes: Per-version PodDisruptionBudget

## New Feature

### What Changed
`RestateDeployment` has a new optional field, `spec.podDisruptionBudget`. It is a
pass-through `PodDisruptionBudget` `.spec` without `selector`. The operator creates one budget per version
that selects only that version's pods: by `pod-template-hash` in ReplicaSet mode, by
`serving.knative.dev/configuration` in Knative mode. The budget is owned by the version's ReplicaSet or
Configuration and is garbage-collected with it.

### Why This Matters
A budget created next to the `RestateDeployment` can only select the pod template's labels, which match
every version. While older versions drain, their healthy pods count toward that budget, so a node drain
can evict every pod of the latest version at once. Restate then can't reach the deployment it routes new
invocations to until a replacement pod is ready.

### Impact on Users
- Existing deployments: no change unless the field is set.
- New deployments: set `podDisruptionBudget: { maxUnavailable: 1 }` to keep at least one pod of each
  version serving during voluntary disruptions.
- `minAvailable: 1` on a version scaled to one replica blocks drains of that pod's node; prefer
  `maxUnavailable`.
- Custom RBAC (not the bundled Helm chart) needs `get,create,patch,delete` on `poddisruptionbudgets` in
  the `policy` API group. The bundled chart already grants it.
