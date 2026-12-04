# Release Notes: Pin the operator image by digest in the Helm chart

## New Feature

### What Changed
The `restate-operator-helm` chart has a new value, `image.digest`. When it is set to a sha256 digest,
the operator Deployment runs `<image.repository>@<image.digest>` and leaves out the version tag.
An empty value keeps the current behaviour, `<image.repository>:<version>`.

### Why This Matters
Some registries hold an image only by its digest, for example a copy of a release made with
`imgpkg copy`, which keeps digests and drops tags. Pinning by digest also guarantees which build
runs, whatever happens to a tag later.

### Impact on Users
- Existing deployments: no change unless `image.digest` is set.
- New deployments: set `image.digest` to run a specific build. The chart refuses a value that is not
  `sha256:` followed by 64 lowercase hex digits.
