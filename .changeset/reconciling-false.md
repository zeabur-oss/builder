---
default: patch
---

# One kubectl wait ends on every build outcome

A `BuildRun` now has `Reconciling=False` once it succeeds, fails or is cancelled, and a `Build` has it once a run of its current generation has finished. `kubectl wait --for=condition=Reconciling=False buildrun/<name>` ends on every outcome. Read `.status.phase` and `.status.reason` for the result.
