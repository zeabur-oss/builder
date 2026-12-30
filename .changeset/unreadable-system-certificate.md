---
default: patch
---

# A certificate in the system store that cannot be read no longer stops Builder

The controller and the agent skip it, as the build Job does. A registry CA that holds no certificate is now an error.
