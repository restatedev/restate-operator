# Release Notes for Issue #195: Raise log replication as a cluster grows

## New Feature

### What Changed
`spec.cluster.logReplication` sets the number of nodes each log record is copied to. With
`autoProvision` it is passed to provisioning, and on a running cluster the operator raises log
replication to it once at least `2 * logReplication - 1` log-servers are ready. The live value is
reported in `status.observed.logReplication`.

### Why This Matters
A cluster scaled from one node to three kept writing one copy of each record.

### Impact on Users
- Apply the new CRDs before or with the upgrade; the previous CRDs reject the new status field.
- The operator now reaches each Restate node's port 5122 on every cluster, not only with
  `autoProvision`.
- Clusters that do not set the field keep their log replication.

### Migration Guidance
To raise log replication after scaling a cluster to three nodes:

```yaml
spec:
  compute:
    replicas: 3
  cluster:
    logReplication: 2
```

### Related Issues
- Issue #195: Log replication stays at its provisioned value when a cluster grows
