# Use the AI builder in GitHub Actions

Start with [Dockerfile or Railpack](README.md). Neither calls a model. Try the agent if your app needs a custom build and you want help writing the Dockerfile.

For a manual run, put [publish-agent.yml](publish-agent.yml) and [publish-app.yml](../../.github/workflows/publish-app.yml) in your app’s `.github/workflows/` on the default branch. Open **Actions → Publish app with the AI builder → Run workflow**. This publishes to the same `latest` tag as the standard example. A service tracking that tag may update.

The example runs Ollama on the runner without an API key. Downloading the model and running inference use runner disk, memory and time. Choose a small model that supports tool calls. If the root Dockerfile exists, Builder uses it and skips the model. Otherwise the agent reads files, generates a Dockerfile and tries it with BuildKit. A failed trial stops publication. Review the Dockerfile in the log and commit it to avoid future model calls.

The local example uses an 8,192-token context. Large repositories can exceed it, and CPU inference can time out. Try a smaller project or use a hosted model.

## Use a hosted model

In **Settings → Secrets and variables → Actions**, create the repository secret `BUILDER_MODEL_KEY` and variable `BUILDER_MODEL` with your provider’s model ID. Replace the job’s `with` block as shown below. Choose `openai`, `anthropic`, `gcp.gemini` or `openrouter`. The provider may receive source code and build logs and may charge for usage. Only run trusted code.

```yaml
    with:
      mode: agent
      provider: openai
      model: ${{ vars.BUILDER_MODEL }}
    secrets:
      model_key: ${{ secrets.BUILDER_MODEL_KEY }}
```

## Ask a coding agent to adapt the workflow

> Keep the default Dockerfile and Railpack workflow unchanged. Add the manual agent workflow. Check my server architecture and use a tool-capable model. Ask before sending source to an external provider. Reference secrets by name only. Show me the diff and explain which tag it updates before running it.
