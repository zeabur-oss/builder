---
default: major
---

# Builds reach private addresses only when an administrator lists them

The controller connects to the Git server and the notify targets of a Build at public addresses. For one at a private address, the chart value `allowedPrivateHosts` lists its host and port. Keel from the Zeabur Catalog needs no entry.

**Before the upgrade:** list the addresses your Builds use, and add each one that is private to `allowedPrivateHosts`.

```sh
kubectl get builds -A -o json | jq -r '.items[].spec | .source.git.url, .notify[]?.url | values' | sort -u
```

A Build whose server isn't listed keeps its last image. Its `SourceReady` condition names the host to add.
