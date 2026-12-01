# Release Notes: Optional namespace-wide deny for a RestateCluster

## New Feature

### What Changed
`spec.security.isolateNamespace: true` makes the `deny-all` network policy select every pod in the
cluster's namespace, where it selected only the Restate pods before. A new policy,
`allow-canary-egress`, gives the operator's credential canary Jobs (`restate-pia-canary`,
`restate-wi-canary` and `restate-azure-wi-canary`) the egress the Restate pods have: DNS, the public
internet, the cluster's `networkEgressRules` and, with an AWS Pod Identity role, the Pod Identity
agent.

### Why This Matters
A pod that is not a Restate pod, such as a canary or anything else placed in the namespace, was
selected by no policy and could reach and be reached by any pod in the Kubernetes cluster. A
namespace that holds only the cluster can now deny all traffic by default.

### Impact on Users
- Existing deployments: no change. The field defaults to `false`.
- With the field set: any pod in the namespace that is neither a Restate pod nor a canary loses all
  traffic until a policy of its own admits it. On GKE, the workload identity canary reaches the
  metadata server only through a `networkEgressRules` entry for it, as the Restate pods do.
- Turning the field off again restores the previous selector and removes `allow-canary-egress`.
