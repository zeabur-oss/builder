---
default: patch
---

# The controller no longer deletes or replaces Secrets

Kubernetes deletes the Secrets a run or a Build owns together with their BuildRun or Build, and the controller keeps only the Secret rights it uses: get, create and patch.

Each run now gets its own copy of the buildkitd client certificates, named after the run.
