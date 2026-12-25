---
default: patch
---

# A Build's images stay when its first reconcile runs again

The controller deletes the images that an earlier Build of the same name left. When a later step of a new Build's first reconcile failed, the next attempt deleted them again, together with what the new Build had pushed by then. The record of pushed repositories now names the Build's UID and the registry, and the controller deletes only images that another Build pushed to the registry in use now.

Records written by v0.3.10 and earlier have no UID, and the controller deletes nothing based on them. A record gets its UID the next time its Build pushes. If you delete a Build before that, its images stay in the registry, and you delete them yourself. [Registry tokens and cleanup](https://github.com/zeabur-oss/builder/blob/main/docs/operations/registry-tokens.mdx#permissions) shows how to list these records.

Cancelling a run deletes only its own Job.
