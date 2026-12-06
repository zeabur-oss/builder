---
default: patch
---

# A build no longer waits forever for a buildkitd that cannot start

While a build waits for its buildkitd Pod, its message names the cause: the newest Warning event of the Pod or its cache claim, such as `FailedAttachVolume`, the container's waiting reason, or, when the Pod is never created, the StatefulSet's `FailedCreate` event. If the Pod is not ready within the build deadline (`--job-deadline`, 1 hour by default), the build fails with `InfraError`. The controller now lists events in its own Namespace.
