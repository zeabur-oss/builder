# Publish a Zeabur Builder image from GitHub Actions

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

Build on a standard GitHub-hosted Linux runner without giving GitHub access to your cluster. This example publishes to GHCR. A green run confirms publication. Check rollout separately in Zeabur OSS.

1. In your app repository, copy [publish-app.yml](../../.github/workflows/publish-app.yml) and [publish.yml](publish.yml) into `.github/workflows/` on the default branch. Keep both filenames. For an ARM64 server change `architecture` to `arm64` in `publish.yml`. The app must be at the repository root.
2. Enable Actions and allow the repository to publish packages. Under **Actions → Publish app → Run workflow**, select the default branch and a mode. Start with **auto**. Only run trusted revisions. Keep credentials out of the checkout and exclude `.git` and local configuration from the build context.
3. Copy the image reference from the summary. In Zeabur OSS choose **New → Docker image**, set the listening port and apply. New GHCR packages are private by default. Under **More settings → Private registry**, use `ghcr.io`, your GitHub username and a classic personal access token with `read:packages` for a user who can read the package.
4. For subsequent updates, deploy `:latest` and configure Keel under **Settings → Automatic updates → New image under the same tag**. Check ready replicas after the scheduled check. To select a specific build instead, use the digest from the summary or the workflow's `image` output.

## Choose a mode

| Mode | What runs |
| --- | --- |
| `auto` | Use the root Dockerfile if present, otherwise Railpack. |
| `dockerfile` | Require the root Dockerfile. |
| `railpack` | Use Railpack and Builder's non-root image step even if a Dockerfile exists. |
| `agent` | Use the root Dockerfile if present. Otherwise the agent reads source files, generates a Dockerfile and tries it with BuildKit. A failed trial stops publication. |

## Enable the agent

Under **Settings → Secrets and variables → Actions**, add repository variables `BUILDER_PROVIDER` (one of `openai`, `anthropic`, `gcp.gemini`, `openrouter`) and `BUILDER_MODEL` (a model ID supporting tool calls). Add the provider key as the repository **secret** `BUILDER_MODEL_KEY`. Select **agent** when starting a run.

The provider can receive source code and build diagnostics and may charge for each run. The generated Dockerfile appears in the run log. Each run starts fresh. To avoid repeated model calls, review the generated instructions and commit a Dockerfile. This workflow does not save plans to GHCR.

## Publish on push

To opt in, add `push: { branches: [main] }` alongside `workflow_dispatch` under `on` in the caller. Replace `main` with your default branch. Pushes use `auto` without a model key. Use one architecture per image. Each publication replaces `:latest` and the commit tag, including reruns. Use the digest for reproducibility.
