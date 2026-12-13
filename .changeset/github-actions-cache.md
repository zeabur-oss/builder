---
default: minor
---

# Keep buildkitd's state in the GitHub Actions cache

Builds on GitHub-hosted runners keep buildkitd's state, its layers and cache mounts, in the Actions cache, as the cluster keeps it on a volume. Only the default branch saves it. Other branches restore it. Set `cache: false` to build without it.
