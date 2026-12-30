<p align="center">
  <img src="./assets/readme/hero.zh-CN.gif" width="100%"
       alt="CrabPort v0.2 —— 基于 Rust + GPUI 0.3 的跨平台终端工作区，集成 Blocks 模式、多窗格分屏同步输入、SFTP、SSH 隧道、代理与审批式轻量 AI Agent">
</p>

<p align="center">
  <a href="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml"><img alt="CI" src="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml/badge.svg?branch=dev"></a>
  <a href="https://github.com/chi11321/CrabPort/releases"><img alt="Release" src="https://img.shields.io/badge/release-v0.2.1-6366f1.svg"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.100%2B-orange.svg">
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong> · <a href="README.zh-TW.md">繁體中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a>
</p>

---

**CrabPort** 是一款基于 Rust 与 [GPUI 0.3](https://github.com/zed-industries/gpui) 构建的 GPU 加速跨平台终端工作区，将 SSH、Telnet、串口、本地终端、SFTP、SSH 隧道、代理路由、**Blocks 模式**、**多窗格同步输入**与**审批式轻量 AI Agent** 收入同一原生窗口。

每条主机配置独立携带 AES-256-GCM 加密凭据、跳板机/代理链与串口参数；打开终端标签页后，SFTP 传输中心、端口转发、历史与代码片段、实时多磁盘监控以及可感知所有分屏的 AI 助手即刻就绪。

## 界面截图

### Blocks 模式、多窗格分屏、同步输入与 AI Agent
![Blocks 模式分屏、同步输入与多窗格 AI Agent](assets/screenshots/blocks-split-agent.png)

### 主页工作区 —— 会话与隧道管理
| 会话分组管理 | SSH 隧道管理 |
| :---: | :---: |
| ![主页会话工作区](assets/screenshots/home-sessions.png) | ![主页隧道工作区](assets/screenshots/home-tunnels.png) |

### 多磁盘占用浮窗与 Blocks 命令栏
![Blocks 模式与多磁盘占用浮窗](assets/screenshots/disk-popover.png)

## 功能特性

<p align="center">
  <img src="./assets/readme/features.zh-CN.svg" width="100%"
       alt="CrabPort v0.2 功能特性：Blocks 模式与智能补全、多窗格分屏与同步输入、审批式 AI Agent、多协议终端、SFTP 传输中心、SSH 隧道、代理与受信任主机、历史与代码片段、RGBA 主题编辑器、内置静默更新与加密凭据库">
</p>

### Blocks 模式、内联 `/agent` 与智能补全
- **全量虚拟化命令块**：每条命令与 ANSI 彩色输出独立成块，支持块级 + 块内行级双层虚拟滚动（解除 300 行截断限制）、底部自动跟随滚动、自定义 Blocks 快捷键、文件路径粘贴，以及进入 `vim`、`htop`、`less`、`tmux` 等全屏 TUI 时自动无感回退至经典 PTY。
- **Blocks 内联 `/agent` 与上下文选择**：在命令栏直接输入 `/agent` 即可在单个命令块内完成多轮 AI 对话与工具审批，支持输入框内切换模型、按原生块/Agent 块筛选挂载上下文，以及全量文本选中与复制。
- **全链路智能补全**：融合会话/持久化历史、全局**代码片段**（支持按名称或命令文本检索）、内置 TOML 规范 + 社区 `tldr-pages` 索引、本机登录 Shell `PATH` 扫描以及本地/远程 SSH 目录补全，支持 `Tab` / `→` 连续逐级补全与虚拟滚动浏览完整列表。
- **输出可点击链接**：按住 `⌘+左键`（macOS）/ `Ctrl+左键`（Windows & Linux）可在访达/文件管理器中打开目录、用默认应用打开文件（兼容 `:line:col` 与 OSC 8 超链接），或在浏览器打开网页链接。
- **块内搜索与行过滤**：`⌘/Ctrl+F` 在当前窗格或命令块内实时高亮匹配项，开启**过滤按钮**后仅渲染匹配行，再次按下搜索快捷键即可关闭。

### 多窗格分屏与同步输入
- 支持将标签拖拽至终端上下左右四边自动预览分屏、跨标签合并/拆出窗格、FLIP 布局缓动重排，并持久化各窗格分屏比例。
- 一键开启**同步输入（Sync Input）**，草稿与命令实时广播至同标签页下的全部终端窗格。

## 内置轻量 AI Agent

每个终端标签页自带独立的轻量 AI Agent（`crabport-agent`），可同时访问该标签页下的**所有分屏终端**：读取屏幕与命令块输出、带外执行或在实时终端输入命令、读取本地文件、通过隧道发起 HTTP 请求、管理临时隧道及 SFTP 文件传输。

<p align="center">
  <img src="./assets/readme/ai-agent.zh-CN.svg" width="100%"
       alt="AI Agent 工具调用审批卡片：展示目录、确切命令与预期结果，右侧为拒绝与允许按钮，以及按工具粒度的确认/允许/拒绝权限设置">
</p>

所有操作都先经过你的确认。每次工具调用均以审批卡片明确展示待执行的命令或路径；你也可以在「**设置 → AI → Agent 权限**」中按单个工具配置「询问 / 允许 / 拒绝」，长对话会自动压缩上下文以持续推进任务。

## 架构概览

<p align="center">
  <img src="./assets/readme/architecture.zh-CN.svg" width="100%"
       alt="架构图：crabport-core 加密配置库经由 crabport-proxy 流向共享 tokio 运行时的 SSH/Telnet/串口/本地 PTY 后端，驱动基于 GPUI 0.3 的分屏工作区、crabport-blocks、SFTP 传输中心、隧道与 crabport-agent">
</p>

所有核心无头引擎（`crabport-blocks`、`crabport-agent`、`crabport-terminal`、`crabport-sftp`、`crabport-ssh`、`crabport-proxy`、`crabport-tunnel`）均与 GPUI 零耦合、共享统一 `tokio` 运行时，并具备独立单元测试。

## 下载安装

前往 [Releases 页面](https://github.com/chi11321/CrabPort/releases) 下载最新 v0.2 版本 —— 安装后即可通过**内置静默更新器**自动择优加速源、校验 SHA-256 并无感下载重启升级。

| 平台 | 下载文件 | 说明 |
|------|----------|------|
| macOS (Apple Silicon) | `CrabPort-v*-macos-aarch64.dmg` | 打开 `.dmg`，将 CrabPort 拖入 `/Applications` |
| macOS (Intel) | `CrabPort-v*-macos-x86_64.dmg` | 打开 `.dmg`，将 CrabPort 拖入 `/Applications` |
| Linux (x64) | `CrabPort-v*-linux-x86_64.AppImage` | `chmod +x` 后直接运行，内置运行时库 |
| Linux (arm64) | `CrabPort-v*-linux-aarch64.AppImage` | `chmod +x` 后直接运行，内置运行时库 |
| Windows (x64) | `CrabPort-v*-windows-x86_64.zip` | 解压后运行 `CrabPort.exe` |
| Windows (arm64) | `CrabPort-v*-windows-arm64.zip` | 解压后运行 `CrabPort.exe` |

**macOS 首次启动提示**：若系统提示“无法验证开发者”，右键点击应用 → 选择**打开**，或在终端执行：

```bash
xattr -cr /Applications/CrabPort.app
```

## 从源码构建

### 环境要求
- **Rust 1.100+**（推荐通过 [rustup](https://rustup.rs/) 安装）
- **macOS**：Xcode Command Line Tools（`xcode-select --install`）
- **Windows**：Visual Studio Build Tools（MSVC 工具链）
- **Linux（Debian/Ubuntu）**：

```bash
sudo apt-get install -y \
  libx11-dev libx11-xcb-dev libxcb1-dev libxcb-randr0-dev \
  libxcb-keysyms1-dev libxcb-icccm4-dev libxcb-image0-dev \
  libxcb-shape0-dev libxcb-xfixes0-dev libxcb-cursor-dev \
  libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev wayland-protocols \
  libgl1-mesa-dev libegl1-mesa-dev libvulkan-dev \
  libfontconfig1-dev libfreetype6-dev \
  libasound2-dev libpulse-dev libdbus-1-dev \
  libssl-dev pkg-config
```

### 编译、运行与打包

```bash
git clone https://github.com/chi11321/CrabPort.git
cd CrabPort

cargo run                 # Debug 模式运行
cargo build --release     # Release 构建
```

使用 [cargo-bundle](https://github.com/burtonageo/cargo-bundle)（需 v0.12+）打包各平台安装包：

```bash
cargo install cargo-bundle --locked
```

| 平台 | 命令 | 产物 |
|------|------|------|
| macOS | `cargo bundle --release --format dmg` | `target/release/bundle/dmg/CrabPort.dmg` |
| Linux | `cargo bundle --release --format appimage` | `target/release/bundle/appimage/CrabPort_*.AppImage` |
| Windows | `cargo build --release` 后手动压缩 `CrabPort.exe` | `CrabPort.exe`（`.zip`） |

## 数据存储位置

| 平台 | 目录 |
|------|------|
| macOS | `~/Library/Application Support/crabport/` |
| Linux | `~/.local/share/crabport/` |
| Windows | `%APPDATA%\crabport\` |

- `crabport.db` —— SQLite 数据库（主机、加密凭据、片段、隧道、代理、分组、Known Hosts）
- `.key` —— 随机生成的 AES-256 主密钥（**请妥善备份，切勿删除**，否则已存凭据无法解密）
- `config.toml` —— 应用配置（语言、主题、动效速度、Blocks 偏好、AI 权限）
- `themes/` 与 `blocks/` —— 自定义 RGBA 主题文件与用户自定义 TOML 命令补全规范

## 技术栈

<p align="center">
  <img src="./assets/readme/tech-stack.zh-CN.svg" width="100%"
       alt="技术栈：Rust 2024（MSRV 1.100+）、GPUI 0.3、gpui-component 1.1、gpui-animation 0.3.2、russh、russh-sftp、alacritty_terminal、serialport、crabport-blocks、crabport-agent、rusqlite、aes-gcm、tokio、smol、rust-i18n">
</p>

## 路线图

<p align="center">
  <img src="./assets/readme/roadmap.zh-CN.svg" width="100%"
       alt="路线图：v0.2.1 已完成 Blocks 全量虚拟渲染与内联 /agent 执行、多窗格分屏同步输入、多窗格 AI Agent、SFTP 传输中心、SSH 隧道与代理、RGBA 主题编辑器、Known Hosts、内置静默更新；后续规划 AI Agent 图片粘贴与视觉输入、加密跨设备同步与插件系统">
</p>

## 许可证

[Apache License 2.0](LICENSE) · Copyright © 2026 ch1ll321
