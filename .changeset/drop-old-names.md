---
default: major
---

# An upgrade from v0.2 goes through v0.3 first

The chart no longer says which new name replaced a value name of v0.2, such as `githubApp.secretName`: it ignores the old names. If you run v0.2, rename the values as the v0.3.0 release notes say and upgrade to v0.3 before this version. If you run v0.3, you have nothing to do.
