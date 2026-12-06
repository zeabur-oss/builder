---
default: minor
---

# A build whose buildkitd does not start fails with `BuildkitdNotStarted`

A build whose buildkitd Pod is not ready within the build deadline now fails with the new reason `BuildkitdNotStarted` instead of `InfraError`, so a client can tell a daemon that never started from a build that was interrupted. The message still names the cause. A client built on an older `zeabur-builder-api` reads it as `Unknown`.
