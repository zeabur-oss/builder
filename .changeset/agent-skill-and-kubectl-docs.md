---
default: patch
---

# A Builder skill for agents, and kubectl steps on the build pages

`npx skills add zeabur-oss/builder` adds the zeabur-builder skill, which tells an agent how to create a Build, wait for its run with `kubectl wait --for=condition=Reconciling=False`, and read why a run failed, without printing a Secret. The pages on triggers, private repositories, external registries and rollouts each gain a "Do the same with kubectl" section with the objects to apply, and "Create your first Build" now waits for the run instead of the Build.
