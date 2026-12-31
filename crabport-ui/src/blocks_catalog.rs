//! Background loader and cache manager for Blocks's declarative TOML completion
//! specs (`{data_dir}/crabport/blocks/completions/*.toml`) and the community
//! `tldr-pages` command catalog (`{data_dir}/crabport/blocks/tldr-index.json`).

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
/// and if `config.blocks.auto_download_catalog` is enabled and the cache is
/// missing or older than 7 days, trigger a silent background download.
pub fn init_on_startup() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Ok(blocks_dir) = crabport_core::config::blocks_data_dir() else {
        return;
    };
    crabport_blocks::warm_local_available_commands();
    let stats = crabport_blocks::reload_global_catalog(Some(&blocks_dir));
    tracing::info!(
        total = stats.total_commands,
        builtin = stats.builtin_commands,
        community = stats.community_commands,
        user_files = stats.user_spec_files,
        "blocks completion catalog loaded"
    );

    let auto_dl = crabport_core::config::with(|cfg| cfg.blocks.auto_download_catalog);
    if auto_dl && cache_needs_refresh(&blocks_dir.join("tldr-index.json")) {
        spawn_download(blocks_dir, None);
    }
}

/// Force a fresh reload of user `completions/*.toml` + cached `tldr-index.json`
/// without network traffic.
pub fn reload_local_specs() -> crabport_blocks::CatalogStats {
    let blocks_dir = crabport_core::config::blocks_data_dir().ok();
    crabport_blocks::reload_global_catalog(blocks_dir.as_deref())
}

/// Trigger a background download of the latest `tldr-pages` command index,
/// calling `on_done` on a background thread when finished (pass `cx.refresh_windows`
/// via `AsyncApp` from UI callers).
pub fn refresh_catalog_background(on_done: impl FnOnce(Result<crabport_blocks::CatalogStats, String>) + Send + 'static) {
    let Ok(blocks_dir) = crabport_core::config::blocks_data_dir() else {
        on_done(Err("cannot determine data dir".to_string()));
        return;
    };
    spawn_download(blocks_dir, Some(Box::new(on_done)));
}

/// Ensure `{data_dir}/crabport/blocks/completions/` exists (seeding a tiny sample
/// file if empty) and open it in the OS file manager.
pub fn open_custom_specs_dir() -> Result<PathBuf, String> {
    let dir = crabport_core::config::blocks_completions_dir().map_err(|e| e.to_string())?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let sample = dir.join("example.toml.disabled");
    if !sample.exists()
        && fs::read_dir(&dir)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false)
    {
        let _ = fs::write(
            &sample,
            "# Rename to `custom.toml` to enable your own Blocks command completions.\n\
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

type DoneCallback = Box<dyn FnOnce(Result<crabport_blocks::CatalogStats, String>) + Send>;

fn spawn_download(blocks_dir: PathBuf, on_done: Option<DoneCallback>) {
    if DOWNLOADING.swap(true, Ordering::AcqRel) {
        return;
    }
    *LAST_ERROR.lock() = None;

    std::thread::Builder::new()
        .name("blocks-catalog-fetch".to_string())
        .spawn(move || {
            let result = fetch_and_cache(&blocks_dir);
            match &result {
                Ok(stats) => {
                    tracing::info!(
                        total = stats.total_commands,
                        community = stats.community_commands,
                        "blocks community command catalog updated"
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, "blocks community command catalog download failed");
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

fn fetch_and_cache(blocks_dir: &Path) -> Result<crabport_blocks::CatalogStats, String> {
    use std::io::Read;

    let client = reqwest::blocking::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| format!("init HTTP client: {e}"))?;

    let mut last_err = String::from("no catalog URLs configured");
    let mut downloaded: Option<String> = None;

    for &url in crabport_blocks::TLDR_INDEX_URLS {
        match client
            .get(url)
            .header("User-Agent", "CrabPort-Blocks-Catalog/1.0")
            .send()
        {
            Ok(resp) => {
                if !resp.status().is_success() {
                    last_err = format!("{url}: HTTP {}", resp.status().as_u16());
                    continue;
                }
                let mut body = String::new();
                match resp.take(MAX_INDEX_BYTES).read_to_string(&mut body) {
                    Ok(_) if body.contains("\"commands\"") => {
                        downloaded = Some(body);
                        break;
                    }
                    Ok(_) => last_err = format!("unexpected response payload from {url}"),
                    Err(e) => last_err = format!("{url}: {e}"),
                }
            }
            Err(e) => last_err = format!("{url}: {e}"),
        }
    }

    let body = downloaded.ok_or(last_err)?;
    fs::create_dir_all(blocks_dir).map_err(|e| format!("create blocks cache dir: {e}"))?;
    let target = blocks_dir.join("tldr-index.json");
    let tmp = blocks_dir.join("tldr-index.json.tmp");
    fs::write(&tmp, body.as_bytes()).map_err(|e| format!("write temp cache: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| format!("commit cache file: {e}"))?;

    Ok(crabport_blocks::reload_global_catalog(Some(blocks_dir)))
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
