---
default: minor
---

# A build no longer waits for the node with its cache

With storage that belongs to one node, such as K3s's `local-path`, a Namespace's builds could run only on the node with their cache. When that node had no room, or the label of `builds.nodeSelector` moved to another node, they waited, even if another node was empty.

If buildkitd now finds no node for 2 minutes, the controller deletes the cache and buildkitd starts on any node that may run builds and has room. That build starts with an empty cache. `BuildRun.status.node` shows where a build ran. The controller gets the right to read PersistentVolumeClaims in its own Namespace.

A build's buildkitd now requests 512 MiB of memory instead of 256 MiB, so that it starts on a node that has the memory. The limit stays 1 GiB. To keep the old request, set `buildkitd.resources.requests.memory` to `256Mi`. After the upgrade, the first build of each Namespace starts with an empty cache.

A buildkitd that waits for a node now takes new settings at once, such as a smaller memory request. Before, it kept the old settings and its build went on waiting.
