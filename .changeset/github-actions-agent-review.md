---
default: minor
---

# Review the Dockerfile with the agent in GitHub Actions

A new reusable workflow, `review-dockerfile.yml`, trial-builds the root Dockerfile on a schedule. If it no longer builds, the agent gets the failure and fixes it. If there is none, the agent writes one. The result is a pull request, and nothing is published. Agent mode in `build-and-push.yml` still publishes what the model writes, and its job summary and the docs now warn that no one reviewed that Dockerfile.
