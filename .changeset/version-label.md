---
default: patch
---

# The chart's objects carry its version in the label `app.kubernetes.io/version`

Zeabur reads it from the Deployment `zeabur-builder` to say when Zeabur Builder must be updated, however it was installed.
