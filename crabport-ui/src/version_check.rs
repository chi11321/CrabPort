//! Built-in update checker, auto-mirror benchmarker, verified downloader, and in-place self-updater.
//!
//! [`check_for_updates`] queries the GitHub Releases API in the background, matches the release
//! asset for the current OS/architecture (`CrabPort-{tag}-{os}-{arch}.{dmg|AppImage|zip}`), and
//! updates the global [`UpdateController`] entity held in [`crate::app_state::AppState`].
//!
//! When a newer version is available and in-place self-updating is supported for the current
//! installation, the user can trigger a seamless built-in update directly from the toast
//! notification or the About window:
//!
//! 1. Parallel 128 KiB range probes benchmark direct GitHub and common GitHub release proxy
//!    mirrors (`mirror.rs`) and rank them fastest-first.
//! 2. The release package is streamed with live progress updates and verified against its
//!    expected byte size and GitHub SHA-256 digest (`sha256.rs`). If a mirror fails mid-stream,
//!    the downloader automatically falls back to the next ranked mirror.
//! 3. The verified package is installed atomically in place (`installer.rs`) and a detached
//!    restart helper is spawned.
//! 4. The app releases its single-instance lock and calls `cx.quit()`, handing off seamlessly
//!    to the newly installed version.

mod installer;
mod mirror;
mod sha256;
#[cfg(any(target_os = "windows", test))]
mod zip_extract;

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{App, Context, Entity, WeakEntity};
use crabport_core::t;
use semver::Version;
use tracing::{info, warn};

pub use installer::{POST_UPDATE_WAIT_PID_ARG, UpdateTarget, handle_post_update_startup};
use sha256::{Sha256, format_hex, parse_sha256_digest};

use crate::components::notification::{Notification, NotificationController, NotificationLevel};

/// GitHub releases API endpoint for the single latest release.
const API_URL: &str = "https://api.github.com/repos/chi11321/CrabPort/releases/latest";

/// Browser-openable release page fallback when the JSON omits `html_url`.
const RELEASE_PAGE_BASE: &str = "https://github.com/chi11321/CrabPort/releases/latest";

/// `User-Agent` header value. GitHub's API rejects requests without one.
pub(crate) const USER_AGENT: &str = concat!("CrabPort/", env!("CARGO_PKG_VERSION"));

/// Stable notification id for update toasts so state transitions update in place.
const UPDATE_TOAST_ID: &str = "update-available";

/// Maximum wall-clock timeout for streaming a full release archive.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(1_800);

/// Matched release binary asset for the current OS and CPU architecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    pub sha256: Option<[u8; 32]>,
}

/// Information about the newest published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// Original GitHub tag, e.g. `v0.2.0`.
    pub tag: String,
    /// Version without a leading `v`, e.g. `0.2.0`.
    pub version: String,
    /// Browser URL of the release page.
    pub html_url: String,
    /// Matched downloadable asset for this platform, if present in the release.
    pub asset: Option<ReleaseAsset>,
}

/// Live UI-facing state of the built-in updater.
#[derive(Debug, Clone, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        release: ReleaseInfo,
        can_self_update: bool,
    },
    Benchmarking {
        release: ReleaseInfo,
    },
    Downloading {
        release: ReleaseInfo,
        mirror_name: &'static str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Installing {
        release: ReleaseInfo,
    },
    Restarting {
        version: String,
    },
    Failed {
        error: String,
        release: Option<ReleaseInfo>,
        can_self_update: bool,
    },
}

impl UpdateStatus {
    /// Normalized download progress in `[0.0, 1.0]` when downloading a known-size asset.
    pub fn download_fraction(&self) -> f32 {
        match self {
            Self::Downloading {
                downloaded_bytes,
                total_bytes: Some(total),
                ..
            } if *total > 0 => (*downloaded_bytes as f64 / *total as f64).clamp(0.0, 1.0) as f32,
            _ => 0.0,
        }
    }

    /// True while a check, benchmark, download, install, or restart is actively running.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking
                | Self::Benchmarking { .. }
                | Self::Downloading { .. }
                | Self::Installing { .. }
                | Self::Restarting { .. }
        )
    }
}

/// Progress messages emitted by the background self-update worker thread.
#[derive(Debug, Clone)]
pub enum UpdateWorkerMessage {
    Benchmarking,
    Downloading {
        mirror_name: &'static str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Installing,
    ReadyToRestart {
        version: String,
    },
    Cancelled,
    Failed(String),
}

/// Shared GPUI entity managing update checks, mirror-accelerated downloads, and restarts.
///
/// Stored globally in [`crate::app_state::AppState`] so both the main window toast
/// notifications and the About window observe the exact same live state.
pub struct UpdateController {
    status: UpdateStatus,
    cancel: Option<Arc<AtomicBool>>,
    notifications: Option<WeakEntity<NotificationController>>,
}

impl Default for UpdateController {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateController {
    pub fn new() -> Self {
        Self {
            status: UpdateStatus::Idle,
            cancel: None,
            notifications: None,
        }
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    pub fn set_notifications(&mut self, notifications: WeakEntity<NotificationController>) {
        self.notifications = Some(notifications);
    }

    /// Check GitHub for a newer release.
    ///
    /// When `silent_errors` is `true` (startup check), network/API errors leave the status
    /// untouched instead of surfacing an error state, and a newer release pushes a persistent
    /// toast notification. When `false` (manual check from About), errors and up-to-date status
    /// are reflected directly in [`Self::status`].
    pub fn check_for_updates(&mut self, silent_errors: bool, cx: &mut Context<Self>) {
        if self.status.is_busy() {
            return;
        }
        let current = env!("CARGO_PKG_VERSION");
        info!(
            "version_check: starting check, current version = {}",
            current
        );
        self.status = UpdateStatus::Checking;
        cx.notify();

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            let result = smol::unblock(fetch_latest_release).await;
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(release) if is_newer(&release.version, current) => {
                        let can_self_update =
                            release.asset.is_some() && UpdateTarget::detect().is_some();
                        info!(
                            "version_check: update available ({} -> {}), can_self_update={}",
                            current, release.version, can_self_update
                        );
                        this.status = UpdateStatus::Available {
                            release,
                            can_self_update,
                        };
                        if silent_errors {
                            this.sync_toast(cx);
                        }
                    }
                    Ok(release) => {
                        info!(
                            "version_check: up to date (current={}, latest={})",
                            current, release.version
                        );
                        this.status = UpdateStatus::UpToDate;
                    }
                    Err(err) => {
                        warn!("version_check: release check failed: {err}");
                        if silent_errors {
                            this.status = UpdateStatus::Idle;
                        } else {
                            this.status = UpdateStatus::Failed {
                                error: err,
                                release: None,
                                can_self_update: false,
                            };
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Start benchmarking mirrors, downloading, verifying, installing, and restarting.
    pub fn start_install(&mut self, cx: &mut Context<Self>) {
        if self.status.is_busy() {
            return;
        }
        let release = match &self.status {
            UpdateStatus::Available {
                release,
                can_self_update: true,
            } => release.clone(),
            UpdateStatus::Failed {
                release: Some(release),
                can_self_update: true,
                ..
            } => release.clone(),
            _ => return,
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = async_channel::unbounded::<UpdateWorkerMessage>();
        self.cancel = Some(Arc::clone(&cancel));
        self.status = UpdateStatus::Benchmarking {
            release: release.clone(),
        };
        self.sync_toast(cx);
        cx.notify();

        let worker_release = release.clone();
        let spawned = std::thread::Builder::new()
            .name("crabport-update-installer".into())
            .spawn(move || {
                download_and_install(&worker_release, cancel, |msg| {
                    let _ = tx.send_blocking(msg);
                });
            });

        if let Err(err) = spawned {
            self.cancel = None;
            self.status = UpdateStatus::Failed {
                error: format!("failed to start update worker: {err}"),
                release: Some(release),
                can_self_update: true,
            };
            self.sync_toast(cx);
            cx.notify();
            return;
        }

        let weak = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            while let Ok(msg) = rx.recv().await {
                let mut should_quit = false;
                let _ = weak.update(cx, |this, cx| {
                    match msg {
                        UpdateWorkerMessage::Benchmarking => {
                            this.status = UpdateStatus::Benchmarking {
                                release: release.clone(),
                            };
                        }
                        UpdateWorkerMessage::Downloading {
                            mirror_name,
                            downloaded_bytes,
                            total_bytes,
                        } => {
                            this.status = UpdateStatus::Downloading {
                                release: release.clone(),
                                mirror_name,
                                downloaded_bytes,
                                total_bytes,
                            };
                        }
                        UpdateWorkerMessage::Installing => {
                            this.status = UpdateStatus::Installing {
                                release: release.clone(),
                            };
                        }
                        UpdateWorkerMessage::ReadyToRestart { version } => {
                            this.cancel = None;
                            this.status = UpdateStatus::Restarting { version };
                            should_quit = true;
                        }
                        UpdateWorkerMessage::Cancelled => {
                            this.cancel = None;
                            this.status = UpdateStatus::Available {
                                release: release.clone(),
                                can_self_update: true,
                            };
                        }
                        UpdateWorkerMessage::Failed(error) => {
                            this.cancel = None;
                            this.status = UpdateStatus::Failed {
                                error,
                                release: Some(release.clone()),
                                can_self_update: true,
                            };
                        }
                    }
                    this.sync_toast(cx);
                    cx.notify();
                });

                if should_quit {
                    cx.update(|cx| {
                        // Release the single-instance lock before quitting so the
                        // newly launched version claims it without contention.
                        crate::app_state::AppState::release_single_instance_lock(cx);
                        cx.quit();
                    });
                    break;
                }
            }
        })
        .detach();
    }

    /// Request cancellation of an in-flight mirror benchmark or download.
    pub fn cancel_install(&mut self) {
        if let Some(flag) = self.cancel.as_ref() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Push or update the main window's persistent update toast to reflect [`Self::status`].
    fn sync_toast(&self, cx: &mut Context<Self>) {
        let Some(weak_notif) = self.notifications.as_ref() else {
            return;
        };
        let Some(notif_entity) = weak_notif.upgrade() else {
            return;
        };
        let current = env!("CARGO_PKG_VERSION");
        let updater = cx.entity().clone();

        let toast = match &self.status {
            UpdateStatus::Available {
                release,
                can_self_update,
            } => {
                let mut n =
                    Notification::new(t!("version_check.update_available.title").to_string())
                        .level(NotificationLevel::Warning)
                        .id(UPDATE_TOAST_ID)
                        .message(t!(
                            "version_check.update_available.message",
                            current = current,
                            latest = release.version.as_str()
                        ))
                        .duration(Duration::ZERO);
                if *can_self_update {
                    let updater = updater.clone();
                    n = n.action(
                        t!("version_check.action.update_now").to_string(),
                        move |_w, cx| {
                            updater.update(cx, |u, cx| u.start_install(cx));
                        },
                    );
                } else {
                    let url = release.html_url.clone();
                    n = n.action(
                        t!("version_check.action.view_details").to_string(),
                        move |_w, cx| {
                            cx.open_url(&url);
                        },
                    );
                }
                Some(n)
            }
            UpdateStatus::Benchmarking { .. } => {
                let updater = updater.clone();
                Some(
                    Notification::new(t!("version_check.status.updating_title").to_string())
                        .level(NotificationLevel::Info)
                        .id(UPDATE_TOAST_ID)
                        .message(t!("version_check.status.benchmarking").to_string())
                        .action(
                            t!("version_check.action.cancel").to_string(),
                            move |_w, cx| {
                                updater.update(cx, |u, _| u.cancel_install());
                            },
                        )
                        .duration(Duration::ZERO),
                )
            }
            UpdateStatus::Downloading {
                mirror_name,
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                let progress = format_download_progress(*downloaded_bytes, *total_bytes);
                let msg = if progress.is_empty() {
                    t!(
                        "version_check.status.downloading_mirror",
                        mirror = *mirror_name
                    )
                    .to_string()
                } else {
                    t!(
                        "version_check.status.downloading_progress",
                        mirror = *mirror_name,
                        progress = progress.as_str()
                    )
                    .to_string()
                };
                let updater = updater.clone();
                Some(
                    Notification::new(t!("version_check.status.updating_title").to_string())
                        .level(NotificationLevel::Info)
                        .id(UPDATE_TOAST_ID)
                        .message(msg)
                        .action(
                            t!("version_check.action.cancel").to_string(),
                            move |_w, cx| {
                                updater.update(cx, |u, _| u.cancel_install());
                            },
                        )
                        .duration(Duration::ZERO),
                )
            }
            UpdateStatus::Installing { .. } => Some(
                Notification::new(t!("version_check.status.updating_title").to_string())
                    .level(NotificationLevel::Info)
                    .id(UPDATE_TOAST_ID)
                    .message(t!("version_check.status.installing").to_string())
                    .duration(Duration::ZERO),
            ),
            UpdateStatus::Restarting { version } => Some(
                Notification::new(t!("version_check.status.updating_title").to_string())
                    .level(NotificationLevel::Success)
                    .id(UPDATE_TOAST_ID)
                    .message(
                        t!(
                            "version_check.status.restarting",
                            version = version.as_str()
                        )
                        .to_string(),
                    )
                    .duration(Duration::ZERO),
            ),
            UpdateStatus::Failed {
                error,
                release: Some(release),
                can_self_update,
            } => {
                let mut n = Notification::new(t!("version_check.status.failed_title").to_string())
                    .level(NotificationLevel::Danger)
                    .id(UPDATE_TOAST_ID)
                    .message(
                        t!(
                            "version_check.status.install_failed",
                            error = error.as_str()
                        )
                        .to_string(),
                    )
                    .duration(Duration::ZERO);
                if *can_self_update {
                    let updater = updater.clone();
                    n = n.action(
                        t!("version_check.action.retry").to_string(),
                        move |_w, cx| {
                            updater.update(cx, |u, cx| u.start_install(cx));
                        },
                    );
                } else {
                    let url = release.html_url.clone();
                    n = n.action(
                        t!("version_check.action.manual_download").to_string(),
                        move |_w, cx| {
                            cx.open_url(&url);
                        },
                    );
                }
                Some(n)
            }
            _ => None,
        };

        if let Some(n) = toast {
            notif_entity.update(cx, |c, cx| c.upsert(n, cx));
        }
    }
}

/// Entry point called at app startup from `CrabportApp::wire`.
///
/// Wires the main window's notification controller into the global [`UpdateController`]
/// and triggers a silent background release check.
pub fn check_for_updates(notifications: Entity<NotificationController>, cx: &mut App) {
    let updater = crate::app_state::AppState::updater(cx);
    updater.update(cx, |u, cx| {
        u.set_notifications(notifications.downgrade());
        u.check_for_updates(true, cx);
    });
}

/// Format downloaded/total bytes into a concise progress label like `"42% (8.4 / 20.0 MB)"`.
pub fn format_download_progress(downloaded_bytes: u64, total_bytes: Option<u64>) -> String {
    match total_bytes {
        Some(total) if total > 0 => {
            let pct = ((downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) * 100.0).round()
                as u32;
            format!(
                "{pct}% ({:.1} / {:.1} MB)",
                downloaded_bytes as f64 / 1_048_576.0,
                total as f64 / 1_048_576.0
            )
        }
        _ if downloaded_bytes > 0 => format!("{:.1} MB", downloaded_bytes as f64 / 1_048_576.0),
        _ => String::new(),
    }
}

/// Returns the expected GitHub Release asset filename for this OS and CPU architecture,
/// matching `.github/workflows/release.yml`.
pub fn current_asset_name(tag: &str) -> Option<String> {
    asset_name_for(tag, std::env::consts::OS, std::env::consts::ARCH)
}

fn asset_name_for(tag: &str, os: &str, arch: &str) -> Option<String> {
    let (os_part, ext) = match os {
        "macos" => ("macos", "dmg"),
        "linux" => ("linux", "AppImage"),
        "windows" => ("windows", "zip"),
        _ => return None,
    };
    let arch_part = match arch {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        _ => return None,
    };
    Some(format!("CrabPort-{tag}-{os_part}-{arch_part}.{ext}"))
}

/// Fetches the latest release from GitHub (blocking; call from a worker thread).
pub fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_redirects(5)
        .http_status_as_error(false)
        .build()
        .into();

    let mut resp = agent
        .get(API_URL)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;

    let status = resp.status();
    let body = resp
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_to_string()
        .map_err(|e| format!("failed to read response body (status={status}): {e}"))?;

    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    parse_release(&body)
}

fn parse_release(body: &str) -> Result<ReleaseInfo, String> {
    parse_release_for_asset(body, current_asset_name)
}

fn parse_release_for_asset<F>(body: &str, asset_name_fn: F) -> Result<ReleaseInfo, String>
where
    F: FnOnce(&str) -> Option<String>,
{
    let json: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing tag_name".to_string())?
        .trim()
        .to_string();
    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or(RELEASE_PAGE_BASE)
        .to_string();

    let expected_name = asset_name_fn(&tag);
    let asset = expected_name.and_then(|want| {
        json.get("assets")?.as_array()?.iter().find_map(|item| {
            let name = item.get("name")?.as_str()?;
            if name != want {
                return None;
            }
            let download_url = item.get("browser_download_url")?.as_str()?.to_string();
            let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            let sha256 = item
                .get("digest")
                .and_then(|v| v.as_str())
                .and_then(parse_sha256_digest);
            Some(ReleaseAsset {
                name: name.to_string(),
                download_url,
                size,
                sha256,
            })
        })
    });

    Ok(ReleaseInfo {
        version: tag.trim_start_matches(['v', 'V']).to_string(),
        tag,
        html_url,
        asset,
    })
}

/// Benchmarks GitHub direct + proxy mirrors, downloads & SHA-256 verifies `asset`, installs it
/// atomically over the current installation, and spawns the detached restart helper.
pub fn download_and_install<F>(
    release: &ReleaseInfo,
    cancelled: Arc<AtomicBool>,
    mut on_message: F,
) where
    F: FnMut(UpdateWorkerMessage),
{
    let Some(asset) = release.asset.as_ref() else {
        on_message(UpdateWorkerMessage::Failed(
            "no matching release package for this platform".into(),
        ));
        return;
    };
    let Some(target) = UpdateTarget::detect() else {
        on_message(UpdateWorkerMessage::Failed(
            "in-place update is unavailable for this installation".into(),
        ));
        return;
    };

    on_message(UpdateWorkerMessage::Benchmarking);
    let mirrors = match mirror::benchmark_mirrors(&asset.download_url, asset.size, &cancelled) {
        Ok(m) => m,
        Err(_) if cancelled.load(Ordering::Relaxed) => {
            on_message(UpdateWorkerMessage::Cancelled);
            return;
        }
        Err(e) => {
            on_message(UpdateWorkerMessage::Failed(e));
            return;
        }
    };

    info!(
        "version_check: ranked mirrors = {:?}",
        mirrors
            .iter()
            .map(|m| (m.name, m.probe_bps))
            .collect::<Vec<_>>()
    );

    let mut staged = match target.stage_file() {
        Ok(f) => f,
        Err(e) => {
            on_message(UpdateWorkerMessage::Failed(e));
            return;
        }
    };

    let mut last_err = String::from("all download mirrors failed");
    let mut downloaded_ok = false;

    for candidate in &mirrors {
        if cancelled.load(Ordering::Relaxed) {
            on_message(UpdateWorkerMessage::Cancelled);
            return;
        }

        // Truncate and rewind staging file before each mirror attempt.
        if let Err(e) = staged
            .as_file_mut()
            .set_len(0)
            .and_then(|()| staged.as_file_mut().seek(SeekFrom::Start(0)))
        {
            on_message(UpdateWorkerMessage::Failed(format!(
                "failed to reset staging file: {e}"
            )));
            return;
        }

        info!(
            "version_check: downloading {} via {} ({} B/s probe)",
            asset.name, candidate.name, candidate.probe_bps
        );
        on_message(UpdateWorkerMessage::Downloading {
            mirror_name: candidate.name,
            downloaded_bytes: 0,
            total_bytes: (asset.size > 0).then_some(asset.size),
        });

        match stream_and_verify_from_url(
            candidate.name,
            &candidate.url,
            asset,
            staged.as_file_mut(),
            &cancelled,
            &mut on_message,
        ) {
            Ok(()) => {
                downloaded_ok = true;
                break;
            }
            Err(DownloadError::Cancelled) => {
                on_message(UpdateWorkerMessage::Cancelled);
                return;
            }
            Err(DownloadError::Failed(err)) => {
                warn!("version_check: mirror {} failed: {err}", candidate.name);
                last_err = format!("{} ({err})", candidate.name);
            }
        }
    }

    if !downloaded_ok {
        on_message(UpdateWorkerMessage::Failed(last_err));
        return;
    }

    on_message(UpdateWorkerMessage::Installing);
    match target.install_and_spawn_restart(staged) {
        Ok(()) => {
            info!(
                "version_check: installed v{}, handing off to restart helper",
                release.version
            );
            on_message(UpdateWorkerMessage::ReadyToRestart {
                version: release.version.clone(),
            });
        }
        Err(err) => {
            warn!("version_check: install failed: {err}");
            on_message(UpdateWorkerMessage::Failed(err));
        }
    }
}

enum DownloadError {
    Cancelled,
    Failed(String),
}

fn stream_and_verify_from_url<F>(
    mirror_name: &'static str,
    url: &str,
    asset: &ReleaseAsset,
    out: &mut std::fs::File,
    cancelled: &AtomicBool,
    on_message: &mut F,
) -> Result<(), DownloadError>
where
    F: FnMut(UpdateWorkerMessage),
{
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .max_redirects(8)
        .http_status_as_error(false)
        .build()
        .into();

    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .call()
        .map_err(|e| DownloadError::Failed(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(DownloadError::Failed(format!("HTTP {}", status.as_u16())));
    }
    if let Some(ct) = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        && ct.to_ascii_lowercase().contains("text/html")
    {
        return Err(DownloadError::Failed("unexpected HTML response".into()));
    }

    let header_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let total_bytes = if asset.size > 0 {
        Some(asset.size)
    } else {
        header_len
    };

    let mut reader = resp.body_mut().as_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(DownloadError::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| DownloadError::Failed(format!("read error: {e}")))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        out.write_all(chunk)
            .map_err(|e| DownloadError::Failed(format!("disk write error: {e}")))?;
        hasher.update(chunk);
        downloaded += n as u64;

        if last_emit.elapsed() >= Duration::from_millis(90) {
            on_message(UpdateWorkerMessage::Downloading {
                mirror_name,
                downloaded_bytes: downloaded,
                total_bytes,
            });
            last_emit = Instant::now();
        }
    }

    out.flush()
        .map_err(|e| DownloadError::Failed(format!("disk flush error: {e}")))?;

    if downloaded == 0 {
        return Err(DownloadError::Failed("downloaded empty file".into()));
    }
    if asset.size > 0 && downloaded != asset.size {
        return Err(DownloadError::Failed(format!(
            "size mismatch (expected {}, got {downloaded})",
            asset.size
        )));
    }
    if let Some(expected_sha) = asset.sha256 {
        let actual = hasher.finalize();
        if actual != expected_sha {
            return Err(DownloadError::Failed(format!(
                "SHA-256 mismatch (got {})",
                &format_hex(&actual)[..12]
            )));
        }
    }

    on_message(UpdateWorkerMessage::Downloading {
        mirror_name,
        downloaded_bytes: downloaded,
        total_bytes: total_bytes.or(Some(downloaded)),
    });
    Ok(())
}

fn parse_numeric_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/// Returns true when `latest` is strictly newer than `current`.
///
/// Uses `semver::Version` when both parse cleanly (handling pre-release tags properly) and
/// falls back to numeric dotted comparison for shorthand tags like `1.0`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let latest_s = latest.trim().trim_start_matches(['v', 'V']);
    let current_s = current.trim().trim_start_matches(['v', 'V']);
    if let (Ok(a), Ok(b)) = (Version::parse(latest_s), Version::parse(current_s)) {
        return a > b;
    }
    let (Some(mut a), Some(mut b)) = (
        parse_numeric_version(latest_s),
        parse_numeric_version(current_s),
    ) else {
        return false;
    };
    let len = a.len().max(b.len());
    a.resize(len, 0);
    b.resize(len, 0);
    a > b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.1.7", "0.1.6"));
        assert!(is_newer("v0.2.0", "0.1.6"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("0.2.0", "0.2.0-beta.1"));
        assert!(!is_newer("0.1.6", "0.1.6"));
        assert!(!is_newer("0.1.5", "0.1.6"));
        assert!(!is_newer("garbage", "0.1.6"));
        assert!(!is_newer("0.1.6", "0.1.6.0"));
    }

    #[test]
    fn builds_release_asset_names_matching_ci() {
        assert_eq!(
            asset_name_for("v0.2.0", "macos", "aarch64").as_deref(),
            Some("CrabPort-v0.2.0-macos-aarch64.dmg")
        );
        assert_eq!(
            asset_name_for("v0.2.0", "linux", "x86_64").as_deref(),
            Some("CrabPort-v0.2.0-linux-x86_64.AppImage")
        );
        assert_eq!(
            asset_name_for("v0.2.0", "windows", "x86_64").as_deref(),
            Some("CrabPort-v0.2.0-windows-x86_64.zip")
        );
    }

    #[test]
    fn parses_release_json_with_asset_and_digest() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/chi11321/CrabPort/releases/tag/v0.2.0",
            "assets": [
                {
                    "name": "CrabPort-v0.2.0-macos-aarch64.dmg",
                    "size": 12345678,
                    "digest": "sha256:577c6b99a43f7cc4bdab5750cafc4d06728c816932081dafa27d9bfe0c42b048",
                    "browser_download_url": "https://github.com/chi11321/CrabPort/releases/download/v0.2.0/CrabPort-v0.2.0-macos-aarch64.dmg"
                }
            ]
        }"#;
        let r = parse_release_for_asset(json, |tag| asset_name_for(tag, "macos", "aarch64"))
            .unwrap();
        assert_eq!(r.version, "0.2.0");
        assert_eq!(r.tag, "v0.2.0");
        let asset = r.asset.expect("matched asset");
        assert_eq!(asset.size, 12345678);
        assert!(asset.sha256.is_some());
        assert!(asset.download_url.ends_with(".dmg"));
        assert!(parse_release("{}").is_err());
    }
}
