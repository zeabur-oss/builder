---
default: patch
---

# Railpack plans every build

A change to the source, the root directory or the build variables now takes effect in the next Railpack build. Before, later builds reused the plan of the first successful one, so a new Node.js version, start command or `RAILPACK_*` variable had no effect until a run with `cachePolicy: Ignore`. The layer cache works as before.

The next run of each Railpack Build plans again automatically, and its old plan is cleared from `Build.status.plan`. The `agent` builder still keeps its Dockerfile between builds.
