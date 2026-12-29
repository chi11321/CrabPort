//! Background loader and cache manager for Warp's declarative TOML completion
//! specs (`{data_dir}/crabport/warp/completions/*.toml`) and the community
//! `tldr-pages` command catalog (`{data_dir}/crabport/warp/tldr-index.json`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static DOWNLOADING: AtomicBool = AtomicBool::new(false);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Whether a background community catalog download is currently in progress.
pub fn is_downloading() -> bool {
    DOWNLOADING.load(Ordering::Acquire)
}

/// Most recent download error message, if any.
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().clone()
}

/// Load local cached `tldr-index.json` + user `completions/*.toml` immediately,
/// and if `config.warp.auto_download_catalog` is enabled and the cache is
/// missing or older than 7 days, trigger a silent background download.
pub fn init_on_startup() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Ok(warp_dir) = crabport_core::config::warp_data_dir() else {
        return;
    };
    crabport_warp::warm_local_available_commands();
    let stats = crabport_warp::reload_global_catalog(Some(&warp_dir));
    tracing::info!(
        total = stats.total_commands,
        builtin = stats.builtin_commands,
        community = stats.community_commands,
        user_files = stats.user_spec_files,
        "warp completion catalog loaded"
    );

    let auto_dl = crabport_core::config::with(|cfg| cfg.warp.auto_download_catalog);
    if auto_dl && cache_needs_refresh(&warp_dir.join("tldr-index.json")) {
        spawn_download(warp_dir, None);
    }
}

/// Force a fresh reload of user `completions/*.toml` + cached `tldr-index.json`
/// without network traffic.
pub fn reload_local_specs() -> crabport_warp::CatalogStats {
    let warp_dir = crabport_core::config::warp_data_dir().ok();
    crabport_warp::reload_global_catalog(warp_dir.as_deref())
}

/// Trigger a background download of the latest `tldr-pages` command index,
/// calling `on_done` on a background thread when finished (pass `cx.refresh_windows`
/// via `AsyncApp` from UI callers).
pub fn refresh_catalog_background(on_done: impl FnOnce(Result<crabport_warp::CatalogStats, String>) + Send + 'static) {
    let Ok(warp_dir) = crabport_core::config::warp_data_dir() else {
        on_done(Err("cannot determine data dir".to_string()));
        return;
    };
    spawn_download(warp_dir, Some(Box::new(on_done)));
}

/// Ensure `{data_dir}/crabport/warp/completions/` exists (seeding a tiny sample
/// file if empty) and open it in the OS file manager.
pub fn open_custom_specs_dir() -> Result<PathBuf, String> {
    let dir = crabport_core::config::warp_completions_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let sample = dir.join("example.toml.disabled");
    if !sample.exists()
        && fs::read_dir(&dir)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false)
    {
        let _ = fs::write(
            &sample,
            "# Rename to `custom.toml` to enable your own Warp command completions.\n\
             # `complete_path` accepts: \"none\" | \"all\" | \"dirs\" | \"files\"\n\n\
             [[command]]\n\
             name = \"deploy\"\n\
             description = \"deploy application\"\n\
             complete_path = \"none\"\n\
             [[command.subcommands]]\n\
             name = \"staging\"\n\
             description = \"deploy to staging cluster\"\n\
             [[command.subcommands]]\n\
             name = \"prod\"\n\
             description = \"deploy to production cluster\"\n",
        );
    }

    open_path_in_os(&dir)?;
    Ok(dir)
}

fn cache_needs_refresh(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return true;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    SystemTime::now()
        .duration_since(modified)
        .map_or(true, |age| age >= CACHE_TTL)
}

type DoneCallback = Box<dyn FnOnce(Result<crabport_warp::CatalogStats, String>) + Send>;

fn spawn_download(warp_dir: PathBuf, on_done: Option<DoneCallback>) {
    if DOWNLOADING.swap(true, Ordering::AcqRel) {
        return;
    }
    *LAST_ERROR.lock() = None;

    std::thread::Builder::new()
        .name("warp-catalog-fetch".to_string())
        .spawn(move || {
            let result = fetch_and_cache(&warp_dir);
            match &result {
                Ok(stats) => {
                    tracing::info!(
                        total = stats.total_commands,
                        community = stats.community_commands,
                        "warp community command catalog updated"
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, "warp community command catalog download failed");
                    *LAST_ERROR.lock() = Some(err.clone());
                }
            }
            DOWNLOADING.store(false, Ordering::Release);
            if let Some(cb) = on_done {
                cb(result);
            }
        })
        .ok();
}

fn fetch_and_cache(warp_dir: &Path) -> Result<crabport_warp::CatalogStats, String> {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(FETCH_TIMEOUT))
        .build()
        .new_agent();

    let mut last_err = String::from("no catalog URLs configured");
    let mut downloaded: Option<String> = None;

    for &url in crabport_warp::TLDR_INDEX_URLS {
        match agent
            .get(url)
            .header("User-Agent", "CrabPort-Warp-Catalog/1.0")
            .call()
        {
            Ok(mut resp) => match resp
                .body_mut()
                .with_config()
                .limit(MAX_INDEX_BYTES)
                .read_to_string()
            {
                Ok(body) if body.contains("\"commands\"") => {
                    downloaded = Some(body);
                    break;
                }
                Ok(_) => last_err = format!("unexpected response payload from {url}"),
                Err(e) => last_err = format!("{url}: {e}"),
            },
            Err(e) => last_err = format!("{url}: {e}"),
        }
    }

    let body = downloaded.ok_or(last_err)?;
    fs::create_dir_all(warp_dir).map_err(|e| format!("create warp cache dir: {e}"))?;
    let target = warp_dir.join("tldr-index.json");
    let tmp = warp_dir.join("tldr-index.json.tmp");
    fs::write(&tmp, body.as_bytes()).map_err(|e| format!("write temp cache: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| format!("commit cache file: {e}"))?;

    Ok(crabport_warp::reload_global_catalog(Some(warp_dir)))
}

fn open_path_in_os(dir: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(dir);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(dir);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(dir);
        c
    };
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}
