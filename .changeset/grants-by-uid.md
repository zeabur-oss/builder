---
default: major
---

# A grant of a GitHub App installation names a Namespace by name and UID

Save each grant once after the upgrade; until then builds from private repositories stop. With Zeabur OSS, save the list on **Cluster → Settings → Deploy from GitHub**. Without it, edit the ConfigMap `github-app-installations` and write each Namespace under an installation ID as `<namespace>/<UID>`, such as `team-a/3c1f7a52-8d0e-4b7e-9a35-6f2d1c0b9e48`. `kubectl get namespace team-a -o jsonpath='{.metadata.uid}'` prints the UID. An installation granted to `*` needs no change.

A Build whose Namespace has no such entry stops with `InstallationNotAllowed`. The message says whether the Namespace is missing from the list or its grant must be saved again. A Namespace that you delete and create again needs a new grant.
