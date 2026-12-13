# Publish a Zeabur Builder image from GitHub Actions

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

Build on a standard GitHub-hosted Linux runner without giving GitHub access to your cluster. This example publishes to GHCR. A green run confirms publication. Check rollout separately in Zeabur OSS.

1. In your app repository, copy [publish-app.yml](../../.github/workflows/publish-app.yml) and [publish.yml](publish.yml) into `.github/workflows/` on the default branch. Keep both filenames. For ARM64, add `with: { architecture: arm64 }` below `uses` at the same indentation. The app must be at the repository root.
2. Enable Actions and allow the repository to publish packages. Under **Actions → Publish app → Run workflow**, select the default branch and run it. Only run trusted revisions. Keep credentials out of the checkout and exclude `.git` and local configuration from the build context.
3. Copy the image reference from the summary. In Zeabur OSS choose **New → Docker image**, set the listening port and apply. New GHCR packages are private by default. Under **More settings → Private registry**, use `ghcr.io`, your GitHub username and a classic personal access token with `read:packages` for a user who can read the package.
4. For subsequent updates, deploy `:latest` and configure Keel under **Settings → Automatic updates → New image under the same tag**. Check ready replicas after the scheduled check. To select a specific build instead, use the digest from the summary or the workflow's `image` output.

Builder uses the root Dockerfile when present and Railpack otherwise. No model key or in-cluster Builder installation is needed. To force one, add `with: { mode: dockerfile }` or `with: { mode: railpack }` beside `uses`. See [the optional AI workflow](AGENT.md) to generate a Dockerfile.

## Publish on push

To opt in, uncomment the two `push` lines in `publish.yml`. Replace `main` with your default branch. Pushes use `auto` without a model key. Use one architecture per image. Each publication replaces `:latest` and the commit tag, including reruns. Use the digest for reproducibility.

## Use one workflow file

For a shorter setup, copy only the caller into your app and replace its local `uses` value with `zeabur-oss/builder/.github/workflows/publish-app.yml@COMMIT_SHA`. Replace `COMMIT_SHA` with the full commit ID of a reviewed Builder revision containing this workflow. This also works for the agent example.
