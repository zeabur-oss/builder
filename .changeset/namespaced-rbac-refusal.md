---
default: patch
---

# A build in a Namespace without the controller's RoleBinding fails and names the binding

With `rbac.clusterWide=false`, a build in a Namespace where the controller's namespace ClusterRole is not bound used to wait without an end, retried every 30 seconds. It now fails with `InfraError`, and its message names the rights the controller lacks there and the ClusterRole to bind. The controller asks kube-apiserver with a SelfSubjectAccessReview, so a refusal for another cause, such as a ResourceQuota, is still retried. The chart passes the ClusterRole's name in `ZEABUR_BUILDER_NAMESPACE_ROLE`.
