---
default: patch
---

# A build that cannot connect shows why

When Builder cannot reach a Git host, the GitHub API or a registry, the condition message now names the cause after `client error (Connect)`, such as the failed DNS lookup. The condition reasons are the same.
