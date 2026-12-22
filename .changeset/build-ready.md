---
default: patch
---

# Build readiness follows the newest attempt of the current generation

An older build finishing late can no longer hide a newer failure. While the newest attempt is in progress, `Ready` is `Unknown`. The last successful image remains available.
