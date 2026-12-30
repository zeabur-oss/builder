---
default: minor
---

# A build moves to another node when the one with its cache is full

With storage that belongs to one node, such as K3s's `local-path`, a Namespace's builds could run only on the node with their cache. When that node had no room, they waited, even if another node was empty. The same happened after the label of `builds.nodeSelector` moved to another node.

If buildkitd can't start on that node for 2 minutes and another node that may run builds has room, it now moves there and starts with an empty cache. If no node has room, the build waits and the cache stays. `BuildRun.status.node` shows where a build ran, and `status.movedFrom` where the Namespace's build before it ran, if that was another node.

The controller gets the right to read a PersistentVolume by name, and PersistentVolumeClaims in its own Namespace.

A build's buildkitd now requests 512 MiB of memory instead of 256 MiB, so that it starts on a node that has the memory. The limit stays 1 GiB. To keep the old request, set `buildkitd.resources.requests.memory` to `256Mi`. After the upgrade, the first build of each Namespace starts with an empty cache.

A buildkitd that waits for a node now takes new settings at once, such as a smaller memory request. Before, it kept the old settings and its build went on waiting.
