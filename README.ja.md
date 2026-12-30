<p align="center">
  <img src="./assets/readme/hero.gif" width="100%"
       alt="CrabPort v0.2 — Rust と GPUI 0.3 による GPU アクセラレーション対応ターミナルワークスペース">
</p>

<p align="center">
  <a href="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml"><img alt="CI" src="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml/badge.svg?branch=dev"></a>
  <a href="https://github.com/chi11321/CrabPort/releases"><img alt="Release" src="https://img.shields.io/badge/release-v0.2.0-6366f1.svg"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.100%2B-orange.svg">
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.zh-TW.md">繁體中文</a> · <strong>日本語</strong> · <a href="README.ko.md">한국어</a>
</p>

---

**CrabPort** は、Rust と [GPUI 0.3](https://github.com/zed-industries/gpui) で構築されたクロスプラットフォーム GPU アクセラレーション対応ターミナルワークスペースです。SSH・Telnet・シリアル・ローカルシェル・SFTP・SSH トンネル・プロキシ・**Blocks モード**・**マルチペイン同期入力（Sync Input）**・**承認制 AI エージェント**を 1 つのネイティブウィンドウに統合しています。

ホスト設定ごとに AES-256-GCM で暗号化された認証情報、踏み台／プロキシ、シリアル設定を保持でき、タブを開くと SFTP 転送センター、トンネル、履歴・スニペット、リアルタイムのシステムメトリクス、マルチペイン対応 AI アシスタントがシームレスに連携します。

## スクリーンショット

### Blocks モード・マルチペイン分割・同期入力・AI エージェント
![Blocks モードとマルチペイン分割・同期入力・AI エージェント](assets/screenshots/blocks-split-agent.png)

### ホームワークスペース — セッションとトンネル
| セッション & ホストグループ | SSH トンネル |
| :---: | :---: |
| ![ホームセッション画面](assets/screenshots/home-sessions.png) | ![ホームトンネル画面](assets/screenshots/home-tunnels.png) |

### マルチディスク使用率ポップオーバーと Blocks コンポーザー
![Blocks モードとマルチディスク使用率ポップオーバー](assets/screenshots/disk-popover.png)

## 主な機能

<p align="center">
  <img src="./assets/readme/features.svg" width="100%"
       alt="CrabPort v0.2 機能一覧">
</p>

- **Blocks モード & スマート補完**：コマンドと ANSI 出力を折りたたみ・仮想スクロール対応のブロックとして表示し、`vim` や `htop` などの全画面 TUI では自動的にクラシック PTY へ切り替えます。履歴・**スニペット**・TOML/`tldr-pages`・ログインシェルの `PATH`・ローカル／リモートパスを統合補完し、`Tab` / `→` による連続補完、`⌘/Ctrl+クリック` でのファイル／フォルダ起動、`⌘/Ctrl+F` の**行フィルター**に対応しています。
- **マルチペイン分割 & Sync Input**：タブを上下左右の端へドラッグして分割し、FLIP アニメーションでスムーズに並び替え可能。**Sync Input** を有効にすると、同じタブ内の複数ペインへ同時に入力をブロードキャストできます。
- **承認制マルチペイン AI エージェント**：各タブに軽量 AI エージェント（`crabport-agent`）を内蔵。分割された全ペインの状態を読み取り、コマンド実行・SFTP 転送・トンネル作成を必ず承認カード経由で実行します（ツールごとに「確認 / 許可 / 拒否」を設定可能）。
- **SFTP 転送センター・SSH トンネル・Known Hosts**：タスクごとの一時停止／キャンセル、Shift 範囲選択、Local/Remote/Dynamic ポートフォワーディング、ホスト鍵管理を標準搭載。
- **RGBA テーマエディタ & 内蔵サイレントアップデータ**：HEX/RGBA カラーピッカーでテーマを編集でき、最速ミラー自動選択と SHA-256 検証付きのアプリ内自動更新に対応しています。

## 内蔵軽量 AI エージェント

<p align="center">
  <img src="./assets/readme/ai-agent.svg" width="100%"
       alt="AI エージェント承認カードとツール権限設定">
</p>

## アーキテクチャ

<p align="center">
  <img src="./assets/readme/architecture.svg" width="100%"
       alt="CrabPort v0.2 アーキテクチャ図">
</p>

## ダウンロード

最新の v0.2 ビルドは [Releases ページ](https://github.com/chi11321/CrabPort/releases) から入手できます。初回インストール後は内蔵アップデータからシームレスに更新できます。

| プラットフォーム | パッケージ | 備考 |
|----------------|------------|------|
| macOS (Apple Silicon) | `CrabPort-v*-macos-aarch64.dmg` | `.dmg` を開き `/Applications` へドラッグ |
| macOS (Intel) | `CrabPort-v*-macos-x86_64.dmg` | `.dmg` を開き `/Applications` へドラッグ |
| Linux (x64 / arm64) | `CrabPort-v*-linux-*.AppImage` | `chmod +x` 後に起動（ランタイム同梱） |
| Windows (x64 / arm64) | `CrabPort-v*-windows-*.zip` | 展開して `CrabPort.exe` を実行 |

> **macOS 初回起動時**：未確認開発元の警告が出た場合は、アプリを右クリック → **開く** を選択するか `xattr -cr /Applications/CrabPort.app` を実行してください。

## ソースからビルド

**Rust 1.100+** と各プラットフォームのビルドツールチェーン（macOS Xcode CLT / Windows MSVC / Linux X11・Wayland・Vulkan 開発ライブラリ）が必要です：

```bash
git clone https://github.com/chi11321/CrabPort.git
cd CrabPort

cargo run                 # デバッグ実行
cargo build --release     # リリースビルド
```

## データ保存先

| プラットフォーム | パス |
|----------------|------|
| macOS | `~/Library/Application Support/crabport/` |
| Linux | `~/.local/share/crabport/` |
| Windows | `%APPDATA%\crabport\` |

- `crabport.db` — SQLite データベース（ホスト、暗号化認証情報、スニペット、トンネル、プロキシ、Known Hosts）
- `.key` — 自動生成される AES-256 マスターキー（**削除しないでください**。削除すると保存済み認証情報を復号できません）
- `config.toml` — アプリ設定

## 技術スタック & ロードマップ

<p align="center">
  <img src="./assets/readme/tech-stack.svg" width="100%" alt="CrabPort v0.2 技術スタック">
</p>

<p align="center">
  <img src="./assets/readme/roadmap.svg" width="100%" alt="CrabPort ロードマップ">
</p>

## ライセンス

[Apache License 2.0](LICENSE) · Copyright © 2026 ch1ll321
