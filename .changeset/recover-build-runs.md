---
default: patch
---

# Keep build results and scheduled work across controller restarts

The controller recovers a scheduled revision and a pending Job after an interrupted status write. A stale update cannot reopen a finished run. A new Build ignores runs owned by a deleted Build of the same name.

After a Git lookup fails, the controller waits for a fresh answer before scheduling a build. Early wakeups keep the next poll on schedule. Pushes still wake a Build when Git reports HEAD without a branch name.

A failed registry cleanup no longer blocks cleanup for other Builds in the same sweep.
