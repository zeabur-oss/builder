---
default: patch
---

# The AI builder works with Anthropic models released after this version

Before, a model that the builder did not know yet, such as `claude-opus-5-6`, stopped the run with "`max_tokens` must be set for Anthropic". The same happened with a gateway's own name for a model.

A run now also stops with the model's message when the model refuses the request. Before, the builder asked again until it reached a limit.
