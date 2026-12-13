# 在 GitHub Actions 中用 Zeabur Builder 构建镜像

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

GitHub 托管的标准 Linux runner 会编译应用并将镜像推送到 GHCR。GitHub 无需集群登录信息。工作流成功表示镜像已发布，上线进度请到 Zeabur 开源版查看。

1. 将 [publish-app.yml](../../.github/workflows/publish-app.yml) 和 [publish.yml](publish.yml) 放入应用仓库默认分支的 `.github/workflows/`，保留文件名。应用须位于仓库根目录。如果服务器是 ARM64，把 `publish.yml` 中的 `architecture` 改为 `arm64`。
2. 启用 Actions，确认仓库有权发布软件包。打开 **Actions → Publish app → Run workflow**，选择默认分支和构建模式。首次运行建议用 **auto**。只构建可信的版本。不要把密钥放进仓库，并从构建上下文中排除 `.git` 和本地配置文件。
3. 复制运行摘要中的镜像地址，到 Zeabur 开源版选择**新建** → **Docker 镜像**，确认端口后应用。GHCR 新建的软件包默认为私有。在**更多设置** → **私有 registry** 中填写 `ghcr.io`、有权读取软件包的 GitHub 用户名，以及该账号具有 `read:packages` 权限的个人访问令牌（classic）。
4. 如果希望后续版本自动上线，部署 `:latest`，在**设置** → **自动更新**中选择**同一个标签的新镜像**。等 Keel 按计划检查后，确认副本就绪。要固定版本，使用摘要或工作流输出 `image` 中的 digest。

## 选择构建模式

| 模式 | 行为 |
| --- | --- |
| `auto` | 优先用根目录的 Dockerfile，没有就用 Railpack。 |
| `dockerfile` | 根目录必须有 Dockerfile。 |
| `railpack` | 即使有 Dockerfile 也用 Railpack，由 Builder 设置非 root 用户。 |
| `agent` | 优先用根目录的 Dockerfile。没有时，Agent 会读取代码、生成 Dockerfile，并用 BuildKit 试构建。试构建失败就停止发布。 |

## 启用 Agent

在 **Settings → Secrets and variables → Actions** 的 **Variables** 中添加 `BUILDER_PROVIDER`（可填 `openai`、`anthropic`、`gcp.gemini` 或 `openrouter`）和 `BUILDER_MODEL`（支持工具调用的模型 ID）。将供应商的 API 密钥保存到 **Secrets** 中的 `BUILDER_MODEL_KEY`。运行时选择 **agent**。

模型供应商可能收到源代码和构建错误信息，也可能按次收费。运行日志会显示生成的 Dockerfile。这个工作流不会将构建计划保存到 GHCR，每次都会重新规划。要节省后续模型费用，可以先检查生成的指令，再将 Dockerfile 提交到仓库。

## 每次推送都发布

在 `publish.yml` 的 `on` 下方添加与 `workflow_dispatch` 同级的 `push: { branches: [main] }`。将 `main` 换成默认分支名称。推送时使用 `auto`，不传模型密钥。每个镜像请选择一种架构。重新运行也会覆盖 `:latest` 和该次提交的标签，固定版本请用 digest。
