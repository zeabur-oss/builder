---
default: patch
---

# Update BuildKit to v0.35.2

Builds now run on BuildKit v0.35.2. It fixes security issues in how BuildKit reads local sources and Git tags, and requests that could crash the build daemon. HTTP sources and registry logins are retried after a temporary failure.
