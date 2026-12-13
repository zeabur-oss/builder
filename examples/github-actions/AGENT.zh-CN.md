# 在 GitHub Actions 中使用 AI 构建器

先试试 [Dockerfile 或 Railpack](README.zh-CN.md)，两者都不会调用模型。如果需要自定义构建流程，希望 AI 帮你编写 Dockerfile，再选择 Agent。

把 [publish-agent.yml](publish-agent.yml) 和 [publish-app.yml](../../.github/workflows/publish-app.yml) 放到应用默认分支的 `.github/workflows/`，在 **Actions → Publish app with the AI builder → Run workflow** 手动运行。这会更新普通示例使用的同一个 `latest` 标签。跟踪该标签的服务可能会随之更新。

示例通过 Ollama 在 runner 上运行模型，无需 API 密钥。下载和推理会占用 runner 的磁盘、内存和运行时间，建议选择支持工具调用的小模型。根目录已有 Dockerfile 时直接使用，跳过模型。否则 Agent 会读取源代码、生成 Dockerfile，并交给 BuildKit 试构建。试构建失败就停止发布。检查日志中的 Dockerfile 并提交到仓库，以后就能省去模型调用。

本地示例的上下文长度为 8,192 个 token。大型项目可能超过上限，使用 CPU 推理也可能超时。可以先试用较小的项目或改用外部模型。

## 改用外部模型

在 **Settings → Secrets and variables → Actions** 中添加仓库密钥 `BUILDER_MODEL_KEY` 和变量 `BUILDER_MODEL`，后者填写供应商的模型 ID。按下方示例替换任务中的 `with` 部分。供应商可选 `openai`、`anthropic`、`gcp.gemini` 或 `openrouter`。供应商可能收到源代码和构建日志，并按用量收费。只运行可信的代码。

```yaml
    with:
      mode: agent
      provider: openai
      model: ${{ vars.BUILDER_MODEL }}
    secrets:
      model_key: ${{ secrets.BUILDER_MODEL_KEY }}
```

## 让编程助手调整工作流

> 保留默认的 Dockerfile 和 Railpack 工作流，另外添加手动运行的 Agent 示例。请确认服务器架构，选择支持工具调用的模型。把代码发送给外部供应商前先问我。只引用密钥名。运行前让我看 diff，说明会更新哪个标签。
