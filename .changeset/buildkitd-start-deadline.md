---
default: patch
---

# A build no longer waits forever for a buildkitd that cannot start

While a build waits for its buildkitd Pod, its message names the cause: the newest Warning event of the Pod or its cache claim, such as `FailedAttachVolume`, or the container's waiting reason. If the Pod is not ready within the build deadline (`--job-deadline`, 1 hour by default), the build fails with `InfraError`. The controller now lists events in its own Namespace.
