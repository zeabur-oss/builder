# 在 GitHub Actions 用 Zeabur Builder 建置映像檔

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

GitHub 的標準 Linux runner 會編譯應用程式並把映像檔推到 GHCR。GitHub 不需要叢集的登入資訊。工作流程成功代表映像檔已發佈，上線進度請到 Zeabur 開源版查看。

1. 把 [publish-app.yml](../../.github/workflows/publish-app.yml) 和 [publish.yml](publish.yml) 放進應用程式儲存庫預設分支的 `.github/workflows/`，保留檔名。程式須放在儲存庫根目錄。主機是 ARM64 時，把 `publish.yml` 的 `architecture` 改成 `arm64`。
2. 啟用 Actions，確認儲存庫可以發佈套件。到 **Actions → Publish app → Run workflow**，選預設分支和建置模式。第一次建議用 **auto**。只建置可信任的版本。不要把金鑰放進儲存庫，並從建置內容排除 `.git` 和本機設定檔。
3. 複製執行摘要中的映像檔名稱，到 Zeabur 開源版選**新增** → **Docker 映像檔**，確認連接埠再套用。GHCR 新套件預設為私有。到**更多設定** → **私有 registry** 填入 `ghcr.io`、有權讀取套件的 GitHub 使用者名稱，以及該帳號具備 `read:packages` 權限的個人存取權杖（classic）。
4. 想讓後續版本自動上線，請部署 `:latest`，在**設定** → **自動更新**選**同一個標籤的新映像檔**。等 Keel 依排程檢查後，確認副本就緒。要固定版本，使用摘要或工作流程輸出 `image` 中的 digest。

## 選擇建置模式

| 模式 | 行為 |
| --- | --- |
| `auto` | 優先用根目錄的 Dockerfile，沒有就用 Railpack。 |
| `dockerfile` | 根目錄必須有 Dockerfile。 |
| `railpack` | 即使有 Dockerfile 也用 Railpack，由 Builder 設定非 root 使用者。 |
| `agent` | 優先用根目錄的 Dockerfile。沒有時，Agent 會讀取程式、產生 Dockerfile，並用 BuildKit 試建。試建失敗就停止發佈。 |

## 啟用 Agent

到 **Settings → Secrets and variables → Actions**，在 **Variables** 新增 `BUILDER_PROVIDER`（可填 `openai`、`anthropic`、`gcp.gemini` 或 `openrouter`）和 `BUILDER_MODEL`（支援工具呼叫的模型 ID）。把供應商的 API 金鑰存到 **Secrets** 的 `BUILDER_MODEL_KEY`。執行時選 **agent**。

模型供應商可能收到原始碼與建置錯誤訊息，也可能按次收費。執行日誌會顯示產生的 Dockerfile。這個工作流程不會把建置計畫存到 GHCR，每次都會重新規劃。想省下後續模型費用，可以先審閱產生的指令，再把 Dockerfile 提交到儲存庫。

## 每次推送都發佈

在 `publish.yml` 的 `on` 下方加入與 `workflow_dispatch` 同層的 `push: { branches: [main] }`。把 `main` 換成預設分支名稱。推送時會使用 `auto`，不傳模型金鑰。每個映像檔請選一種架構。重新執行也會覆寫 `:latest` 和該次提交的標籤，固定版本請用 digest。
