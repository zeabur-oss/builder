---
default: minor
---

# A shared cluster can limit the controller to the namespaces that build

The chart splits the controller's ClusterRole in two. Setting `rbac.clusterWide` to `false` binds the Secret and Job rights only in the controller's namespace, and an administrator adds a RoleBinding in each namespace that builds. The default keeps the rights cluster-wide, so an upgrade needs no step.
