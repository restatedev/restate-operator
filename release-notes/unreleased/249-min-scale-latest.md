# Release Notes for Issue #249: Latest-only minScale floor and superseded maxScale ceiling for Knative mode

## New Feature

### What Changed
`spec.knative.minScaleLatest` sets a replica floor for the latest version only. The Configuration the
operator currently routes to gets `autoscaling.knative.dev/min-scale: <minScaleLatest>`. Once a version
is superseded, the operator sets `min-scale` on its Revisions back to `minScale` (0 when unset), so it
scales to zero while its invocations drain. A rollback to a superseded tag restores the floor on that
tag's latest Revision.

`spec.knative.maxScaleSuperseded` sets a replica ceiling for superseded versions only. Once a version
is superseded, the operator sets `max-scale` on its Revisions to `maxScaleSuperseded`, so a version that
is only draining invocations never scales past it. A rollback restores the template's `maxScale`
(unbounded when unset).

The operator patches the Revisions rather than the Configuration template, because changing the
template would create a new Revision for the old version. Knative copies a Revision's autoscaling
annotations to its PodAutoscaler on every reconcile and never rewrites them on an existing Revision.

### Why This Matters
`minScale` is stamped on every version's Configuration and never rewritten, so a floor above 0 holds
pods on every retained version. With `minScale: 0` the latest version typically runs one pod, and
losing that pod's node leaves the deployment with no ready endpoint until a replacement starts.

### Impact on Users
- Nothing changes when `minScaleLatest` and `maxScaleSuperseded` are unset.
- With `minScaleLatest` set, superseded versions' Revisions get a `min-scale` annotation, and with
  `maxScaleSuperseded` set a `max-scale` annotation, owned by the field manager
  `restate-operator/min-scale-latest`.
- A `min-scale` annotation set in `spec.template.metadata.annotations` still takes precedence on the
  latest version.

### Migration Guidance
Set `spec.knative.minScaleLatest` (e.g. `2`) and keep `minScale` at `0` to keep the latest version
warm while old versions scale to zero. Add `maxScaleSuperseded` (e.g. `1`) to cap how far a draining
version can scale.

### Related Issues
- Issue #249: Knative mode: latest-only minScale floor (minScaleLatest)
- Issue #182: retained Configurations keep their minScale pods
