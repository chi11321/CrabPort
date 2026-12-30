<p align="center">
  <img src="./assets/readme/hero.gif" width="100%"
       alt="CrabPort v0.2 —— 基於 Rust + GPUI 0.3 的跨平台終端機工作區，整合 Blocks 模式、多窗格同步輸入、SFTP、SSH 通道與審批式輕量 AI Agent">
</p>

<p align="center">
  <a href="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml"><img alt="CI" src="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml/badge.svg?branch=dev"></a>
  <a href="https://github.com/chi11321/CrabPort/releases"><img alt="Release" src="https://img.shields.io/badge/release-v0.2.1-6366f1.svg"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.100%2B-orange.svg">
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <strong>繁體中文</strong> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a>
</p>

---

**CrabPort** 是一款以 Rust 與 [GPUI 0.3](https://github.com/zed-industries/gpui) 打造的 GPU 加速跨平台終端機工作區，將 SSH、Telnet、序列埠、本機 Shell、SFTP、SSH 通道、代理路由、**Blocks 模式**、**多窗格同步輸入**與**審批式輕量 AI Agent** 整合在單一原生視窗之中。

每筆主機設定皆獨立保存經 AES-256-GCM 加密的憑證、跳板機／代理設定與序列埠參數；開啟終端分頁後，SFTP 傳輸中心、連接埠轉發、歷史與程式碼片段、即時多磁碟監控與支援多分屏的 AI 助手立即隨附啟用。

## 介面截圖

### Blocks 模式、多窗格分割、同步輸入與 AI Agent
![Blocks 模式分割窗格、同步輸入與多窗格 AI Agent](assets/screenshots/blocks-split-agent.png)

### 主頁工作區 —— 工作階段與 SSH 通道
| 工作階段與群組管理 | SSH 通道管理 |
| :---: | :---: |
| ![主頁工作階段](assets/screenshots/home-sessions.png) | ![主頁通道管理](assets/screenshots/home-tunnels.png) |

### 多磁碟用量浮窗與 Blocks 命令列
![Blocks 模式與多磁碟用量浮窗](assets/screenshots/disk-popover.png)

## 核心功能

<p align="center">
  <img src="./assets/readme/features.svg" width="100%"
       alt="CrabPort v0.2 功能總覽">
</p>

- **Blocks 模式、內聯 `/agent` 與智慧補全**：每個指令與 ANSI 輸出各自成塊，支援塊級＋行級雙層虛擬捲動（完整呈現長輸出不截斷）、底部自動跟隨、自訂 Blocks 快捷鍵、檔案路徑貼上與全螢幕 TUI 自動切換；於命令列輸入 `/agent` 即可在單一區塊內進行多輪對話、工具審批與上下文區塊挑選；補全整合歷史記錄、**程式碼片段**、TOML/`tldr-pages`、本機 `PATH` 與本地／遠端目錄，並支援 `⌘/Ctrl+點擊`開啟檔案與 `⌘/Ctrl+F` 塊內搜尋過濾。
- **多窗格分割與同步輸入**：可將分頁拖曳至終端上下左右四邊即時分割、跨分頁合併／拆出與 FLIP 緩動重排；啟用 **Sync Input** 可同時將輸入廣播至同一分頁的所有窗格。
- **審批式多窗格 AI Agent**：每個終端分頁內建 `crabport-agent`，可同時檢視並操作所有分割窗格，每次工具呼叫均需使用者確認（亦可於「設定 → AI」依個別工具調整為詢問／允許／拒絕）。
- **SFTP 傳輸中心、SSH 通道與受信任主機**：支援按任務暫停／取消、Shift 範圍選取、Local/Remote/Dynamic 通道管理與 Known Hosts 金鑰管理。
- **RGBA 主題編輯器與內建靜默更新**：支援自訂 HEX/RGBA 配色，並內建自動擇優鏡像源、SHA-256 驗證與無感重啟更新。

## 內建輕量 AI Agent

<p align="center">
  <img src="./assets/readme/ai-agent.svg" width="100%"
       alt="AI Agent 審批卡片與工具權限設定">
</p>

## 系統架構

<p align="center">
  <img src="./assets/readme/architecture.svg" width="100%"
       alt="CrabPort v0.2 系統架構圖">
</p>

## 下載安裝

前往 [Releases 頁面](https://github.com/chi11321/CrabPort/releases) 下載最新 v0.2 版本：

| 平台 | 下載檔案 | 說明 |
|------|----------|------|
| macOS (Apple Silicon) | `CrabPort-v*-macos-aarch64.dmg` | 開啟 `.dmg` 並將 CrabPort 拖曳至 `/Applications` |
| macOS (Intel) | `CrabPort-v*-macos-x86_64.dmg` | 開啟 `.dmg` 並將 CrabPort 拖曳至 `/Applications` |
| Linux (x64 / arm64) | `CrabPort-v*-linux-*.AppImage` | 執行 `chmod +x` 後直接啟動（已內含相依函式庫） |
| Windows (x64 / arm64) | `CrabPort-v*-windows-*.zip` | 解壓縮後執行 `CrabPort.exe` |

> **macOS 首次啟動**：若出現無法驗證開發者提示，請對應用程式點右鍵 → **開啟**，或執行 `xattr -cr /Applications/CrabPort.app`。

## 從原始碼建置

需要 **Rust 1.100+** 與平台原生編譯工具鏈（macOS Xcode CLT、Windows MSVC、Linux X11/Wayland/Vulkan 開發套件）：

```bash
git clone https://github.com/chi11321/CrabPort.git
cd CrabPort

cargo run                 # Debug 模式
cargo build --release     # Release 建置
```

## 資料儲存位置

| 平台 | 路徑 |
|------|------|
| macOS | `~/Library/Application Support/crabport/` |
| Linux | `~/.local/share/crabport/` |
| Windows | `%APPDATA%\crabport\` |

- `crabport.db` — SQLite 資料庫（主機、加密憑證、片段、通道、代理、Known Hosts）
- `.key` — 隨機產生的 AES-256 主金鑰（**請勿刪除**，否則已存憑證將無法解密）
- `config.toml` — 應用程式設定

## 技術棧與路線圖

<p align="center">
  <img src="./assets/readme/tech-stack.svg" width="100%" alt="CrabPort v0.2 技術棧">
</p>

<p align="center">
  <img src="./assets/readme/roadmap.svg" width="100%" alt="CrabPort 路線圖">
</p>

## 授權條款

[Apache License 2.0](LICENSE) · Copyright © 2026 ch1ll321
