---
default: patch
---

# A Build with a long name builds

A Build whose name has 58 to 63 characters builds. The names of its runs start with the first 57 characters. A Build's name has at most 63 characters, and the API server refuses a longer one.

A build variable whose value has `$(NAME)` in it, such as `$(HOME)/bin`, reaches the build as you wrote it.

`spec.triggers.pollInterval` is 5 seconds at the least. A smaller value counts as `5s`.

A webhook delivery that could not wake every Build is answered with status 503 and the number of Builds it woke. Deliver it again to wake the others.

A namespace's buildkitd keeps running when a build was admitted just before the check for idle ones.

When a registry is reached over HTTPS, the address it names for its tokens has to be HTTPS, as a redirect has to.

The AI builder reads every character of a long build log.
