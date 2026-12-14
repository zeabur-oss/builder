---
default: patch
---

# Git builds and folder uploads work with Zot 2.1.24

Builder now sets the audience of registry tokens to `zot`, the bearer service name in Zeabur Catalog. Zot 2.1.24 rejects tokens without an audience with HTTP 401.
