---
default: patch
---

# Namespaces take turns when builds wait for cluster slots

The namespace that has waited longest since its last slot goes next. The wait message counts the builds ahead in this order.
