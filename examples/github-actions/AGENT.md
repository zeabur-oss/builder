# Use the AI builder in GitHub Actions

Start with [Dockerfile or Railpack](README.md). Neither calls a model. Try the agent if your app needs a custom build and you want help writing the Dockerfile.

In the **app repository**, open **Settings → Secrets and variables → Actions**. Under **Variables**, set `BUILDER_PROVIDER` to `anthropic`, `openai`, `gcp.gemini` or `openrouter` and `BUILDER_MODEL` to a model ID that supports tool calls. Under **Secrets**, add the provider key as `BUILDER_MODEL_KEY`. The provider may receive source code and build logs and charge for usage. Run only trusted revisions.

For a manual run, put [publish-agent.yml](publish-agent.yml) and [publish-app.yml](../../.github/workflows/publish-app.yml) in your app’s `.github/workflows/` on the default branch. Open **Actions → Publish app with the AI builder → Run workflow**. This publishes to the same `latest` tag as the standard example. A service tracking that tag may update.

If the root Dockerfile exists, Builder uses it and skips the model. Otherwise the agent reads files, generates a Dockerfile and tries it with BuildKit. A failed trial stops publication. Review the Dockerfile in the log and commit it to avoid future model calls.

## Ask a coding agent to adapt the workflow

> Keep the default Dockerfile and Railpack workflow unchanged. Add the manual agent workflow. Check my server architecture and use a tool-capable model. Ask before sending source to an external provider. Reference secrets by name only. Show me the diff and explain which tag it updates before running it.
