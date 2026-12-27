---
default: patch
---

# Re-running an old GitHub Actions run no longer moves `latest` back

The reusable GHCR workflow publishes one image at a time per repository. If the default branch has newer commits, re-running an older run fails before the build. Start a new run instead.
