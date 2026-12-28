# Release Notes: Keep versions that invocations have a deployment affinity to

## Bug Fix

### What Changed
When the operator decides whether an old version of a `RestateDeployment` can be removed, it now also
counts invocations that haven't started yet and have a deployment affinity to that version, for example
delayed calls and calls queued behind others. Before, only invocations that had already started on the
version counted.

### Why This Matters
The operator could scale down and remove an old version while invocations were still waiting to run on
it. Those invocations could then no longer start.

### Impact on Users
- Old versions are kept until the invocations with an affinity to them have started and finished. A call
  delayed far into the future keeps its version, and the version's pods, until then.
- When a `RestateDeployment` is deleted with `deletePolicy: drain`, these invocations are reported as
  `unpinned` in `.status.deletion`, under the version they have an affinity to. Invocations with a
  `PREFERRED` affinity can also be counted under the latest version, because Restate may run them there.
- Nothing changes for invocations without a deployment affinity, or for Restate versions that don't
  support it.
- While a Restate cluster is being upgraded from a version without deployment affinity, the operator may
  be unable to check old versions until all nodes run the new version. It keeps them and retries.
- No CRD or Helm chart changes.

### Migration Guidance
No action is needed.
