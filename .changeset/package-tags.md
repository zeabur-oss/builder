---
default: patch
---

# A delayed GitHub Actions build can no longer move `latest` back

The reusable GHCR workflow publishes one image at a time per repository. If a newer commit has already been published, an older run stops before building, even on its first attempt. To publish again after the default branch changes, start a new run.
