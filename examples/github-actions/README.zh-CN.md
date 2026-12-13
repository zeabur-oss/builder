# 在 GitHub Actions 中用 Zeabur Builder 构建镜像

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

GitHub 托管的标准 Linux runner 会编译应用并将镜像推送到 GHCR。GitHub 无需集群登录信息。工作流成功表示镜像已发布，上线进度请到 Zeabur 开源版查看。

1. 将 [publish-app.yml](../../.github/workflows/publish-app.yml) 和 [publish.yml](publish.yml) 放入应用仓库默认分支的 `.github/workflows/`，保留文件名。应用须位于仓库根目录。如果服务器是 ARM64，在 `uses` 下方以相同缩进添加 `with: { architecture: arm64 }`。
2. 启用 Actions，确认仓库有权发布软件包。打开 **Actions → Publish app → Run workflow**，选择默认分支并运行。只构建可信的版本。不要把密钥放进仓库，并从构建上下文中排除 `.git` 和本地配置文件。
3. 复制运行摘要中的镜像地址，到 Zeabur 开源版选择**新建** → **Docker 镜像**，确认端口后应用。GHCR 新建的软件包默认为私有。在**更多设置** → **私有 registry** 中填写 `ghcr.io`、有权读取软件包的 GitHub 用户名，以及该账号具有 `read:packages` 权限的个人访问令牌（classic）。
4. 如果希望后续版本自动上线，部署 `:latest`，在**设置** → **自动更新**中选择**同一个标签的新镜像**。等 Keel 按计划检查后，确认副本就绪。要固定版本，使用摘要或工作流输出 `image` 中的 digest。

Builder 优先使用根目录的 Dockerfile，找不到就使用 Railpack。无需模型密钥，也不用在集群安装 Builder。要指定构建方式，在 `uses` 同级添加 `with: { mode: dockerfile }` 或 `with: { mode: railpack }`。需要 AI 生成 Dockerfile 时，请参阅[可选的 Agent 工作流](AGENT.zh-CN.md)。

## 每次推送都发布

取消 `publish.yml` 中 `push` 和 `branches` 两行的注释。将 `main` 换成默认分支名称。推送时使用 `auto`，不传模型密钥。每个镜像请选择一种架构。重新运行也会覆盖 `:latest` 和该次提交的标签，固定版本请用 digest。

## 只放一份工作流

也可以只复制调用方示例。将 `uses` 改成 `zeabur-oss/builder/.github/workflows/publish-app.yml@COMMIT_SHA`。请将 `COMMIT_SHA` 换成你已审核、包含此工作流的 Builder 完整提交 ID。Agent 示例也适用。
