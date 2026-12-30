---
default: major
---

# Every build is one `BuildRun`

To build again, create a `BuildRun` that names the `Build`. Without `spec.revision` it builds the newest commit, even while the `Build` is suspended. With `cachePolicy: Ignore` it uses no cached layer and no saved plan. A run counts for its `Build` whoever created it, so a successful run made by hand sets `Ready` back to `True`.

An upload belongs to one `BuildRun` too. Its `status.upload` names where to push the archive and the Secret with the token.

**Before the upgrade:** wait until no build is running. A build that runs during the upgrade finishes without an image in its status, and you have to build it again. Then change the scripts that use these:

| Before | Now |
|---|---|
| Annotation `builder.zeabur.com/rebuild` | Create a `BuildRun` |
| Annotation `builder.zeabur.com/plan: fresh` | Create a `BuildRun` with `cachePolicy: Ignore` |
| Annotation `builder.zeabur.com/upload-token-request` and `status.uploadToken` | Create a `BuildRun`, then read its `status.upload` |
| `spec.source.archive.digest` | `spec.revision` of a `BuildRun` |
| Annotation `builder.zeabur.com/details-url` | `spec.source.git.githubApp.commitStatus.targetURL` |
| `status.latestImage`, `latestRevision` and `exposedPorts` of a `Build` | `image`, `revision` and `exposedPorts` in `status.lastSuccessfulRun` |
| `status.lastBuildRunRef` | `status.lastRun.name` |
| `status.remoteRevision` and `resolvedRef` | `status.source.revision` and `status.source.ref` |

The upgrade starts no build. Images stay, and the controller fills the new fields from the BuildRuns. When two runs of a `Build` are unfinished and its `concurrency` is `Replace`, the newer one replaces the older one, even when you created both.

The controller no longer needs `patch` on Secrets in the namespaces that build.
