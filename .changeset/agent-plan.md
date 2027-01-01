---
default: patch
---

# The AI builder follows your Dockerfile and root directory

When you add a `Dockerfile` to the repository or edit it, the next build with the `agent` builder uses it. After you change `contextDir`, the next build plans for the new folder: it takes the Dockerfile there, or else the model writes one. Before, later builds kept the Dockerfile of the first successful build until a run with `cachePolicy: Ignore`.

Other changes, such as a new commit or build variable, still don't call the model again. Saved plans of earlier versions keep working.

`Build.status.plan` and `BuildRun.status` now have `contextDir`. Apply the CRDs of this version before you upgrade the chart, as for every upgrade.
