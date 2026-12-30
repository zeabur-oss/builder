---
default: major
---

# A `ClusterBuilder` no longer has a status

The status of a `ClusterBuilder` only repeated the chart values, so it is gone, with its `Ready` condition and the `READY` column. In scripts, replace `kubectl wait --for=condition=Ready clusterbuilder/<name>` with `kubectl get clusterbuilder <name>`. To see the resources and the number of builds in use, run `helm -n builder-system get values builder --all`.

The controller no longer uses a Lease. After the upgrade, you can delete the one it left with `kubectl -n builder-system delete lease zeabur-builder`.
