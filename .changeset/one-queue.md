---
default: minor
---

# A build that waits for memory or CPU doesn't block other builds

When the cluster has no memory or CPU for a build's buildkitd, the build waits with `InsufficientResources` and other builds start at once. Before, it counted towards `maxConcurrentBuilds` for at least a minute, and only a build whose buildkitd was already running could take over its slot. Once its buildkitd is scheduled, it takes its place in the queue again.

The idle check now also makes room: while a build waits for memory or CPU, the buildkitd that has been idle the longest in another Namespace scales to zero, if that is at least 1 minute.

A build that waits for something else, such as missing credentials, no longer keeps an idle buildkitd running.

Remove `--buildkitd-pending-grace` from the chart value `extraArgs` if you set it. The flag is gone, and the controller fails to start with it. `BuildRun.status.slotReleasedAt` is gone.
