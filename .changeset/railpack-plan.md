---
default: patch
---

# Railpack plans every build

A change to the source, the root directory or the build variables now takes effect in the next Railpack build. Before, later builds reused the plan of the first successful one, so a new Node.js version, start command or `RAILPACK_*` variable had no effect until a run with `cachePolicy: Ignore`. The layer cache works as before.

The next build of each Railpack Build plans again without a step by hand, and its old plan leaves `Build.status.plan`. The `agent` builder still keeps its Dockerfile between builds.
