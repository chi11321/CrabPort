<p align="center">
  <img src="./assets/readme/hero.gif" width="100%"
       alt="CrabPort v0.2 — Rust와 GPUI 0.3 기반 GPU 가속 크로스플랫폼 터미널 워크스페이스">
</p>

<p align="center">
  <a href="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml"><img alt="CI" src="https://github.com/chi11321/CrabPort/actions/workflows/dev.yml/badge.svg?branch=dev"></a>
  <a href="https://github.com/chi11321/CrabPort/releases"><img alt="Release" src="https://img.shields.io/badge/release-v0.2.0-6366f1.svg"></a>
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.100%2B-orange.svg">
</p>

<p align="center">
  <a href="README.md">English</a> · <a href="README.zh-CN.md">简体中文</a> · <a href="README.zh-TW.md">繁體中文</a> · <a href="README.ja.md">日本語</a> · <strong>한국어</strong>
</p>

---

**CrabPort**는 Rust와 [GPUI 0.3](https://github.com/zed-industries/gpui)로 제작된 GPU 가속 크로스플랫폼 터미널 워크스페이스입니다. SSH, Telnet, 시리얼, 로컬 셸, SFTP, SSH 터널, 프록시, **Blocks 모드**, **멀티 팬 동기화 입력(Sync Input)**, 그리고 **승인 기반 경량 AI 에이전트**를 하나의 네이티브 창에 통합했습니다.

각 호스트 항목은 AES-256-GCM으로 암호화된 자격 증명과 프록시/시리얼 설정을 독립적으로 관리하며, 터미널 탭을 열면 SFTP 전송 센터, 포트 포워딩, 명령 히스토리·스니펫, 실시간 시스템 모니터링 및 멀티 팬 인식 AI 어시스턴트가 함께 연결됩니다.

## 스크린샷

### Blocks 모드 · 멀티 팬 분할 · 동기화 입력 · AI 에이전트
![Blocks 모드, 분할 팬, 동기화 입력 및 멀티 팬 AI 에이전트](assets/screenshots/blocks-split-agent.png)

### 홈 워크스페이스 — 세션 및 SSH 터널
| 세션 및 호스트 그룹 | SSH 터널 관리 |
| :---: | :---: |
| ![홈 세션 워크스페이스](assets/screenshots/home-sessions.png) | ![홈 터널 워크스페이스](assets/screenshots/home-tunnels.png) |

### 멀티 디스크 사용량 팝오버 및 Blocks 입력 바
![Blocks 모드와 멀티 디스크 사용량 팝오버](assets/screenshots/disk-popover.png)

## 주요 기능

<p align="center">
  <img src="./assets/readme/features.svg" width="100%"
       alt="CrabPort v0.2 기능 그리드">
</p>

- **Blocks 모드 & 스마트 자동완성**: 명령과 ANSI 출력을 접기 및 가상 스크롤이 가능한 블록으로 렌더링하며, `vim`·`htop`·`tmux` 같은 전체 화면 TUI 실행 시 자동으로 일반 PTY로 전환됩니다. 히스토리, **코드 스니펫**, TOML/`tldr-pages` 스펙, 로컬 로그인 셸 `PATH`, 로컬/원격 경로를 통합 완성하며 `Tab`/`→` 연쇄 완성, `⌘/Ctrl+클릭` 파일·폴더 열기, `⌘/Ctrl+F` **일치 줄 필터링**을 지원합니다.
- **멀티 팬 분할 & Sync Input**: 탭을 상하좌우 가장자리로 드래그해 즉시 분할하고 FLIP 레이아웃 전환으로 재배치할 수 있습니다. **Sync Input**을 켜면 같은 탭의 모든 팬에 명령을 동시에 브로드캐스트합니다.
- **승인 기반 멀티 팬 AI 에이전트**: 탭마다 내장된 `crabport-agent`가 분할된 모든 터미널 팬을 인식하고, 명령 실행·SFTP 전송·터널 생성 전 항상 승인 카드를 표시합니다(도구별 확인 / 허용 / 거부 정책 지원).
- **SFTP 전송 센터 · SSH 터널 · Known Hosts**: 작업별 일시정지/취소, Shift 범위 선택, Local/Remote/Dynamic 포트 포워딩 및 신뢰 호스트 키 관리 기능을 제공합니다.
- **RGBA 테마 편집기 & 내장 자동 업데이터**: HEX/RGBA 컬러 피커로 커스텀 테마를 제작하고, 최적 미러 자동 선택과 SHA-256 무결성 검증을 통한 무중단 업데이트를 지원합니다.

## 내장 경량 AI 에이전트

<p align="center">
  <img src="./assets/readme/ai-agent.svg" width="100%"
       alt="AI 에이전트 승인 카드 및 도구 권한 설정">
</p>

## 아키텍처

<p align="center">
  <img src="./assets/readme/architecture.svg" width="100%"
       alt="CrabPort v0.2 아키텍처 다이어그램">
</p>

## 다운로드

최신 v0.2 빌드는 [Releases 페이지](https://github.com/chi11321/CrabPort/releases)에서 다운로드할 수 있습니다.

| 플랫폼 | 패키지 | 비고 |
|--------|--------|------|
| macOS (Apple Silicon) | `CrabPort-v*-macos-aarch64.dmg` | `.dmg`를 열어 `/Applications`로 드래그 |
| macOS (Intel) | `CrabPort-v*-macos-x86_64.dmg` | `.dmg`를 열어 `/Applications`로 드래그 |
| Linux (x64 / arm64) | `CrabPort-v*-linux-*.AppImage` | `chmod +x` 후 실행 (런타임 포함) |
| Windows (x64 / arm64) | `CrabPort-v*-windows-*.zip` | 압축 해제 후 `CrabPort.exe` 실행 |

> **macOS 최초 실행 안내**: 확인되지 않은 개발자 경고가 표시되면 앱을 우클릭 → **열기**를 선택하거나 `xattr -cr /Applications/CrabPort.app`을 실행하세요.

## 소스에서 빌드

**Rust 1.100+** 및 플랫폼별 빌드 도구(macOS Xcode CLT, Windows MSVC, Linux X11/Wayland/Vulkan 개발 라이브러리)가 필요합니다:

```bash
git clone https://github.com/chi11321/CrabPort.git
cd CrabPort

cargo run                 # 디버그 실행
cargo build --release     # 릴리스 빌드
```

## 데이터 저장 경로

| 플랫폼 | 경로 |
|--------|------|
| macOS | `~/Library/Application Support/crabport/` |
| Linux | `~/.local/share/crabport/` |
| Windows | `%APPDATA%\crabport\` |

- `crabport.db` — SQLite 데이터베이스 (호스트, 암호화 자격 증명, 스니펫, 터널, 프록시, Known Hosts)
- `.key` — 무작위 생성 AES-256 마스터 키 (**삭제하지 마세요**; 삭제 시 저장된 자격 증명을 복호화할 수 없습니다)
- `config.toml` — 애플리케이션 설정

## 기술 스택 & 로드맵

<p align="center">
  <img src="./assets/readme/tech-stack.svg" width="100%" alt="CrabPort v0.2 기술 스택">
</p>

<p align="center">
  <img src="./assets/readme/roadmap.svg" width="100%" alt="CrabPort 로드맵">
</p>

## 라이선스

[Apache License 2.0](LICENSE) · Copyright © 2026 ch1ll321
