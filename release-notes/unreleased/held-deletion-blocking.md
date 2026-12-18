# Release Notes: Report blocking versions while a deletion holds a teardown

## Bug Fix

### What Changed

When a `RestateDeployment` deletion holds the teardown of an unlisted version until a second `/query` response confirms its absence, cleanup now returns that hold inside `CleanupOutcome` instead of aborting the pass with an error. If other versions still have in-flight invocations, `.status.deletion` continues to report those blocking versions and their pending invocation counts while clamping the requeue interval to the earlier of the blocked backoff and the hold re-check.

### Why This Matters

Previously, returning the hold as an error discarded `CleanupOutcome.blocking`, so `.status.deletion` briefly showed `0` pending invocations and an empty `pendingInvocations` list during the ~10-second hold even when other versions were still draining.

### Impact on Users

- Rollout behavior is unchanged.
- During deletion, `.status.deletion` remains accurate when an unlisted version is held alongside draining versions.
- No CRD, status schema, annotation, or Helm chart changes.

### Migration Guidance

None required.

### Related Issues

- Follow-up to #271.
