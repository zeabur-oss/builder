---
default: patch
---

# A spec edit of a Build starts one run, and that run is no longer cancelled at once

A second reconcile right after a spec edit, such as a change of `builderRef`, read a cached `Build` without the status the first one wrote and replaced the run it had just started, which then ended as `Cancelled: the Job was deleted`.
