<p align="center">
  <img src="./assets/readme/hero.gif" width="100%"
       alt="CrabPort v0.2 — a GPU-accelerated Rust terminal workspace with Blocks Mode, multi-pane splits, Sync Input, SFTP, SSH tunnels, proxies, and a permission-gated AI agent">
</p>

<p align="center">
  <a href="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml"><img alt="CI" src="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml/badge.svg?branch=dev"></a>
  <a href="https://github.com/chi11321/CrabPort/releases"><img alt="Release" src="https://img.shields.io/badge/release-v0.2.1-6366f1.svg"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.100%2B-orange.svg">
</p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.zh-TW.md">繁體中文</a> · <a href="README.ja.md">日本語</a> · <a href="README.ko.md">한국어</a>
</p>

---

**CrabPort** is a cross-platform, GPU-accelerated terminal workspace written in Rust and rendered with [GPUI 0.3](https://github.com/zed-industries/gpui) — bringing SSH, Telnet, serial ports, local shells, SFTP, tunnels, proxy routing, **Blocks Mode**, **multi-pane Sync Input**, and a **permission-gated AI agent** into a single native window.

Each host entry carries its own AES-256-GCM encrypted credentials, jump host / proxy chain, and serial parameters. Opening a terminal tab automatically attaches SFTP, port forwarding, shell history, snippets, live system telemetry, and a multi-pane-aware AI assistant.

## Screenshots

### Blocks Mode, Multi-Pane Split, Sync Input & AI Agent
![Blocks Mode with split panes, Sync Input, and multi-pane AI Agent](assets/screenshots/blocks-split-agent.png)

### Home Workspace — Sessions & Tunnels
| Sessions & Host Groups | SSH Tunnels |
| :---: | :---: |
| ![Home Sessions workspace](assets/screenshots/home-sessions.png) | ![Home Tunnels workspace](assets/screenshots/home-tunnels.png) |

### Multi-Disk Telemetry & Blocks Composer
![Blocks Mode with multi-disk usage popover](assets/screenshots/disk-popover.png)

## Features

<p align="center">
  <img src="./assets/readme/features.svg" width="100%"
       alt="CrabPort v0.2 feature grid: Blocks Mode with smart completion, Multi-Pane Splits with Sync Input, permission-gated AI agent, multi-protocol terminal, SFTP Transfer Center, SSH tunnels, proxy routing and known hosts, history and snippets, RGBA Theme Editor, built-in silent updater, and encrypted vault">
</p>

### Blocks Mode, Inline `/agent` & Smart Completion
- **Full-output virtualized command blocks**: every command and its ANSI-colored output live in a collapsible block with two-level viewport + per-line virtualization (no 300-line truncation), sticky bottom auto-scroll, customizable Blocks keybinds, file-path paste, and automatic seamless fallback to classic PTY when entering full-screen TUIs (`vim`, `htop`, `less`, `tmux`).
- **Inline `/agent` blocks & context picker**: type `/agent` directly in the Blocks composer to run multi-turn Agent conversations inside a single block with inline tool approval cards, a searchable provider·model selector, selectable Native/Agent context blocks, and fully copyable output.
- **Context-aware completion**: merges session & persistent history, saved **Code Snippets** (matched by name or command), declarative TOML specs + community `tldr-pages` index, local login-shell `PATH` commands, and local/remote SSH directory entries — with chained `Tab` / `→` completion and virtual scrolling.
- **Clickable output links**: `⌘+Click` (macOS) / `Ctrl+Click` (Windows & Linux) opens local folders in Finder/Explorer, opens files in their default app (including `:line:col` references and OSC 8 hyperlinks), or opens web URLs in your browser.
- **Per-block search & line filter**: press `⌘/Ctrl+F` to search inside a pane or focused block, or toggle the **Filter** button to render only matching lines.

### Multi-Pane Splits & Sync Input
- Drag any terminal tab onto a pane's top, bottom, left, or right edge to split; merge, detach, or rearrange panes with FLIP layout transitions and persistent split ratios.
- Toggle **Sync Input** to mirror drafts and broadcast commands across every pane in a tab simultaneously.

## Built-in Lightweight AI Agent

Every terminal tab carries its own permission-gated AI agent (`crabport-agent`) that can inspect **all split panes** in the tab: read terminal output, run commands out-of-band or directly inside the live shell, read local files, fetch URLs (optionally through a tunnel), create temporary SSH tunnels, and browse or transfer files via SFTP.

<p align="center">
  <img src="./assets/readme/ai-agent.svg" width="100%"
       alt="AI Agent approval card showing the exact directory, command, and expected result with Deny and Allow buttons, next to the tool list and per-tool Confirm / Allow / Deny settings">
</p>

Nothing executes behind your back. Every tool call surfaces an approval card naming the exact command or path; per-tool policies (`Confirm` / `Allow` / `Deny`) live under **Settings → AI → Agent permissions**, and long sessions compact context automatically.

## Architecture

<p align="center">
  <img src="./assets/readme/architecture.svg" width="100%"
       alt="Architecture diagram: crabport-core encrypted vault flows through crabport-proxy to SSH/Telnet/serial/PTY backends on a shared tokio runtime, powering the GPUI 0.3 workspace with SplitTree, crabport-blocks, SFTP Transfer Center, tunnels, and crabport-agent">
</p>

All headless crates (`crabport-blocks`, `crabport-agent`, `crabport-terminal`, `crabport-sftp`, `crabport-ssh`, `crabport-proxy`, `crabport-tunnel`) stay decoupled from GPUI, share a single `tokio` runtime, and are independently unit-tested.

## Download

Grab the latest v0.2 build from the [Releases page](https://github.com/chi11321/CrabPort/releases) — subsequent updates can be installed directly inside CrabPort via the **built-in silent updater** (with automatic mirror selection and SHA-256 verification).

| Platform | Package | Notes |
|----------|---------|-------|
| macOS (Apple Silicon) | `CrabPort-v*-macos-aarch64.dmg` | Open `.dmg` and drag CrabPort to `/Applications` |
| macOS (Intel) | `CrabPort-v*-macos-x86_64.dmg` | Open `.dmg` and drag CrabPort to `/Applications` |
| Linux (x64) | `CrabPort-v*-linux-x86_64.AppImage` | `chmod +x` and run; runtime libraries are bundled |
| Linux (arm64) | `CrabPort-v*-linux-aarch64.AppImage` | `chmod +x` and run; runtime libraries are bundled |
| Windows (x64) | `CrabPort-v*-windows-x86_64.zip` | Extract and run `CrabPort.exe` |
| Windows (arm64) | `CrabPort-v*-windows-arm64.zip` | Extract and run `CrabPort.exe` |

**macOS first-launch note**: if Gatekeeper warns about an unverified developer, right-click the app → **Open**, or run:

```bash
xattr -cr /Applications/CrabPort.app
```

## Build from Source

### Prerequisites
- **Rust 1.100+** ([rustup](https://rustup.rs/))
- **macOS**: Xcode Command Line Tools (`xcode-select --install`)
- **Windows**: Visual Studio Build Tools (MSVC toolchain)
- **Linux (Debian/Ubuntu)**:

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

### Build, Run & Bundle

```bash
git clone https://github.com/chi11321/CrabPort.git
cd CrabPort

cargo run                 # debug
cargo build --release     # release binary
```

To package installers with [cargo-bundle](https://github.com/burtonageo/cargo-bundle) (v0.12+):

```bash
cargo install cargo-bundle --locked
```

| Platform | Command | Output |
|----------|---------|--------|
| macOS | `cargo bundle --release --format dmg` | `target/release/bundle/dmg/CrabPort.dmg` |
| Linux | `cargo bundle --release --format appimage` | `target/release/bundle/appimage/CrabPort_*.AppImage` |
| Windows | `cargo build --release` then zip `CrabPort.exe` | `CrabPort.exe` (`.zip`) |

## Data Storage

| Platform | Directory |
|----------|-----------|
| macOS | `~/Library/Application Support/crabport/` |
| Linux | `~/.local/share/crabport/` |
| Windows | `%APPDATA%\crabport\` |

- `crabport.db` — SQLite database (hosts, encrypted credentials, snippets, tunnels, proxies, groups, known hosts)
- `.key` — randomly generated AES-256 master key (**back it up; do not delete**, or saved credentials cannot be decrypted)
- `config.toml` — application settings (language, theme, motion speed, Blocks preferences, AI permissions)
- `themes/` & `blocks/` — custom RGBA theme files and user TOML completion specs

## Tech Stack

<p align="center">
  <img src="./assets/readme/tech-stack.svg" width="100%"
       alt="Tech stack: Rust 2024 (MSRV 1.100+), GPUI 0.3, gpui-component 1.1, gpui-animation 0.3.2, russh, russh-sftp, alacritty_terminal, serialport, crabport-blocks, crabport-agent, rusqlite, aes-gcm, tokio, smol, rust-i18n">
</p>

## Roadmap

<p align="center">
  <img src="./assets/readme/roadmap.svg" width="100%"
       alt="Roadmap: shipped in v0.2.1 — Blocks Mode with virtualized full output and inline /agent execution, multi-pane splits and Sync Input, multi-pane AI agent, SFTP Transfer Center, SSH tunnels and proxies, RGBA Theme Editor, Known Hosts, built-in updater; next — Agent image paste and vision, encrypted cross-device sync, plugin system">
</p>

## License

[Apache License 2.0](LICENSE) · Copyright © 2026 ch1ll321
