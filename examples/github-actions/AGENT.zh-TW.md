# 在 GitHub Actions 使用 AI 建置器

先試試 [Dockerfile 或 Railpack](README.zh-TW.md)，兩者都不會呼叫模型。需要自訂建置流程，想請 AI 協助撰寫 Dockerfile 時，再選用 Agent。

把 [publish-agent.yml](publish-agent.yml) 和 [publish-app.yml](../../.github/workflows/publish-app.yml) 放到應用程式預設分支的 `.github/workflows/`，到 **Actions → Publish app with the AI builder → Run workflow** 手動執行。這會更新一般範例使用的同一個 `latest` 標籤。追蹤這個標籤的服務可能會跟著更新。

範例在 runner 上用 Ollama 執行模型，不需要 API 金鑰。下載和推論會占用 runner 的磁碟、記憶體與執行時間，建議選能呼叫工具的小型模型。根目錄已有 Dockerfile 時直接沿用，不呼叫模型。否則 Agent 會讀取原始碼、產生 Dockerfile，再交給 BuildKit 試建。試建失敗就停止發佈。可以審閱日誌中的 Dockerfile，提交到儲存庫，省下後續的模型用量。

本機範例的上下文長度為 8,192 個 token。大型專案可能超過上限，用 CPU 推論也可能逾時。可先試用較小的專案或改用外部模型。

## 改用外部模型

在 **Settings → Secrets and variables → Actions** 新增儲存庫密鑰 `BUILDER_MODEL_KEY` 和變數 `BUILDER_MODEL`，後者填入供應商的模型 ID。依下方範例替換工作中的 `with` 區塊。供應商可選 `openai`、`anthropic`、`gcp.gemini` 或 `openrouter`。供應商可能收到原始碼和建置日誌，並依用量計費。只執行可信任的程式碼。

```yaml
    with:
      mode: agent
      provider: openai
      model: ${{ vars.BUILDER_MODEL }}
    secrets:
      model_key: ${{ secrets.BUILDER_MODEL_KEY }}
```

## 交給程式碼助手調整

> 保留預設的 Dockerfile 和 Railpack 工作流程，另外加入手動執行的 Agent 範例。請確認主機架構，選用支援工具呼叫的模型。把程式碼交給外部供應商前先問我。只引用密鑰名稱。執行前讓我看 diff，說明會更新哪個標籤。
