---
default: patch
---

# Poll repositories with many annotated tags faster

The agent now says whether it ran out of time waiting for the model or running a trial build. When it reaches a limit, the message suggests what to do next.

Builder reports which literal build variable exceeds the 128 KiB environment entry limit and how many bytes its value can use. If the API server rejects a Job with HTTP 413, the run ends with `InfraError` and suggests how to reduce the Job size.
