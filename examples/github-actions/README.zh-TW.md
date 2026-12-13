# 在 GitHub Actions 用 Zeabur Builder 建置映像檔

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md)

GitHub 的標準 Linux runner 會編譯應用程式並把映像檔推到 GHCR。GitHub 不需要叢集的登入資訊。工作流程成功代表映像檔已發佈，上線進度請到 Zeabur 開源版查看。

1. 把 [publish-app.yml](../../.github/workflows/publish-app.yml) 和 [publish.yml](publish.yml) 放進應用程式儲存庫預設分支的 `.github/workflows/`，保留檔名。程式須放在儲存庫根目錄。主機是 ARM64 時，在 `uses` 下方以相同縮排加上 `with: { architecture: arm64 }`。
2. 啟用 Actions，確認儲存庫可以發佈套件。到 **Actions → Publish app → Run workflow**，選預設分支並執行。只建置可信任的版本。不要把金鑰放進儲存庫，並從建置內容排除 `.git` 和本機設定檔。
3. 複製執行摘要中的映像檔名稱，到 Zeabur 開源版選**新增** → **Docker 映像檔**，確認連接埠再套用。GHCR 新套件預設為私有。到**更多設定** → **私有 registry** 填入 `ghcr.io`、有權讀取套件的 GitHub 使用者名稱，以及該帳號具備 `read:packages` 權限的個人存取權杖（classic）。
4. 想讓後續版本自動上線，請部署 `:latest`，在**設定** → **自動更新**選**同一個標籤的新映像檔**。等 Keel 依排程檢查後，確認副本就緒。要固定版本，使用摘要或工作流程輸出 `image` 中的 digest。

Builder 會先找根目錄的 Dockerfile，找不到就使用 Railpack。你不需要模型金鑰，也不用在叢集安裝 Builder。要指定建置方式，在 `uses` 同一層加入 `with: { mode: dockerfile }` 或 `with: { mode: railpack }`。需要 AI 產生 Dockerfile 時，請看[選用的 Agent 工作流程](AGENT.zh-TW.md)。

## 每次推送都發佈

取消 `publish.yml` 裡 `push` 和 `branches` 兩行的註解。把 `main` 換成預設分支名稱。推送時會使用 `auto`，不傳模型金鑰。每個映像檔請選一種架構。重新執行也會覆寫 `:latest` 和該次提交的標籤，固定版本請用 digest。

## 只放一份工作流程

只複製呼叫端範例也可以。將 `uses` 改成 `zeabur-oss/builder/.github/workflows/publish-app.yml@COMMIT_SHA`。請把 `COMMIT_SHA` 換成你已審閱、包含此工作流程的 Builder 完整提交識別碼。Agent 範例也適用。
