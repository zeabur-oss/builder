---
default: minor
---

# Keep the build result when the controller stops

Build Jobs start immediately. Finished Jobs stay while the controller is down, even past `--job-ttl`. When the controller returns, it saves any outstanding results on their BuildRuns and deletes Jobs whose retention time has passed.

- The result reaches GitHub after a restart or an outage. The controller retries until GitHub accepts it.
- A branch that returns to an earlier commit is built again.
- `Planning` and `Building` follow the build Pod as it moves.
- The `build` action removes its staging registry at the end of the job, even when publishing fails or is skipped. A job on the default branch saves the build cache when it succeeds.

Apply the new CRDs before you upgrade the chart, as for every upgrade.
