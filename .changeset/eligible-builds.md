---
default: patch
---

# A full namespace leaves free build slots for other namespaces

When several builds can run at once, the oldest waiting builds that fit their namespace limits go first. A build keeps its slot while its buildkitd starts.
