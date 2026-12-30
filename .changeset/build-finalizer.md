---
default: minor
---

# A deleted `Build` goes after its images

Deleting a `Build` stops its builds and deletes its images from the default registry before the `Build` goes. Until then the finalizer `builder.zeabur.com/images` holds it. Before, the images went some time later, and the controller kept a ConfigMap for each `Build` to find them.

While the registry does not answer, the `Build` stays, and so does its Namespace. Its `Ready` condition says why. To delete it without its images, remove the finalizer; see [Registry tokens and cleanup](https://oss.zeabur.com/docs/builder/operations/registry-tokens/).

The upgrade adds the finalizer to every `Build` that has built and pushes to the default registry. If you had changed `spec.output` of a `Build` to another registry before the upgrade, its earlier images stay in the default registry. To have them deleted with the `Build`, add the finalizer to it:

```sh
kubectl -n <namespace> patch build.builder.zeabur.com <name> --type merge -p '{"metadata":{"finalizers":["builder.zeabur.com/images"]}}'
```

The old ConfigMaps are no longer used. To delete them:

```sh
kubectl -n builder-system delete configmap -l builder.zeabur.com/repositories=true
```

The controller now needs `patch` on Builds. It no longer lists or writes ConfigMaps.
