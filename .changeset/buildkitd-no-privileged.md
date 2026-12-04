---
default: patch
---

# buildkitd no longer runs in privileged mode

buildkitd gets only the `SYS_ADMIN`, `NET_ADMIN` and `SYS_PTRACE` capabilities in its user namespace, and the admission policy rejects a buildkitd StatefulSet that is privileged, outside a user namespace, or adds other capabilities. The controller recreates each buildkitd on upgrade.
