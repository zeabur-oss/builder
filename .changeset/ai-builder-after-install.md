---
default: major
---

# You set up the AI builder after the install

The chart no longer creates the ClusterBuilder `agent`: you create and edit it with `kubectl`, as [Build with the AI builder](https://github.com/zeabur-oss/builder/blob/main/docs/builds/ai-builder.mdx) shows, and Helm leaves it alone. If you have `agent.enabled: true` in your values, the upgrade stops before it changes anything. Follow [Keep the AI builder when you upgrade to v0.4](https://github.com/zeabur-oss/builder/blob/main/docs/operations/upgrade-ai-builder.mdx), or Helm deletes the ClusterBuilder you use. If you never turned the AI builder on, you have nothing to do.

The field `spec.agent.image` is gone. The AI builder always runs in the job image of the installed version. Remove the field from ClusterBuilder manifests you keep in Git.

An AI builder that signs in with `tokenExchange` can start its runs: add its `audience` to the new value `admissionPolicy.extraAudiences`. A run whose Job the cluster refuses now fails with the reason, instead of waiting with none.

The values `buildkitd.cacheSize` and `buildkitd.storageClass` set the size and the StorageClass of each Namespace's build cache. A flag in `extraArgs` replaces the same flag from the other values; before, the controller did not start when a flag was there twice.
