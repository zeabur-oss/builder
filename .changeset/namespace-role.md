---
default: minor
---

# Tools can find the role that lets Builder work in a namespace

The ClusterRole `<release>-zeabur-builder-namespace` has the label `builder.zeabur.com/controller-namespace`. Zeabur OSS can use it to allow builds in each project when `rbac.clusterWide` is `false`.

The controller can now only read Builds and ClusterBuilders, and it can no longer write ServiceAccount token Secrets.

A build in a namespace without the RoleBinding now fails with the reason `NamespaceNotAllowed` instead of `InfraError`. With a Git Secret or an uploaded folder, the `SourceReady` condition of the Build has that reason. Apply the CRDs of this version before `helm upgrade`, as for every upgrade.
