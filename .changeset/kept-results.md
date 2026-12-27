---
default: minor
---

# Keep the build result when the controller stops

A build's Job now starts only after the controller has recorded it, and Kubernetes cleans it up only after the controller has saved the result. A controller that was down for longer than the cleanup time no longer loses a finished build.

- The result reaches GitHub after a restart or an outage. The controller retries until GitHub accepts it.
- A branch that returns to an earlier commit is built again.
- `Planning` and `Building` follow the build Pod as it moves.
- The `build` action removes its staging registry at the end of the job, even when publishing fails or is skipped. A job on the default branch saves the build cache when it succeeds.

Apply the new CRDs before you upgrade the chart, as for every upgrade. If you maintain your own RBAC, add `patch` on Jobs in the build namespaces.
