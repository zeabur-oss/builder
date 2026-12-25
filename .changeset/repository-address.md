---
default: major
---

# The address of a repository has no user name or password in it

The API server refuses a Build whose `spec.source.git.url` has a user name or password in it, and a Build saved with one stops with `UnsupportedURL`. Put the user name and password in a Secret and name it in `spec.source.git.credentialsRef`, as [Build private repositories](https://github.com/zeabur-oss/builder/blob/main/docs/builds/private-repos.mdx#use-credentialsref) shows. The user of an SSH URL, such as `git@`, stays in the address.
