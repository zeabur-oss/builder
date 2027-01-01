---
default: patch
---

# The AI builder follows your Dockerfile and root directory

When you add a `Dockerfile` to the repository or edit it, the next build with the `agent` builder uses it. After you change `contextDir`, the next build plans for the new folder: it uses the Dockerfile there, or the model writes one. Previously, later builds kept the Dockerfile from the first successful build until a run with `cachePolicy: Ignore`.

Other changes, such as a new commit or build variable, still don't call the model again. Saved plans from earlier versions keep working.

`Build.status.plan` and `BuildRun.status` now have `contextDir`. Apply the CRDs for this version before you upgrade the chart, as with every upgrade.
