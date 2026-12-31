//! Local PTY backend.
//!
//! Drives a child shell process attached to a pseudoterminal, pumping PTY
//! output into the [`BackendEvent`] broadcast channel as `Data` chunks so
//! the `TerminalSession` can parse them into its own alacritty `Term`.
//!
//! On both platforms the high-level structure is the same:
//!
//! 1. Create the PTY + child shell process via `alacritty_terminal::tty::new`.
//! 2. A reader thread pumps PTY output into the [`BackendEvent`] broadcast
//!    channel (`Data` for every chunk, `Closed` on EOF / read error).
//! 3. A writer task drains a command channel into the PTY's writer handle.
//! 4. A child-exit watcher broadcasts `BackendEvent::Closed` once the child
//!    shell terminates.
//!
//! The Unix implementation uses `alacritty_terminal::tty::new` (which wraps
//! `openpty` + `fork`) and `libc::waitpid` to watch the child, since
//! `alacritty_terminal`'s Unix `Pty` exposes `file()` / `child()` accessors.
//!
//! The Windows implementation also uses `alacritty_terminal::tty::new`,
//! which on Windows calls `conpty::new` — this auto-detects Windows
//! Terminal's improved `conpty.dll`/`OpenConsole.exe` if available, and
//! falls back to the inbox Windows ConPTY API. We do NOT use
//! `alacritty_terminal`'s `EventLoop` even though it exists and Zed uses
//! it — that loop consumes bytes into its own `Term`, but our architecture
//! has `TerminalSession` own the `Term` and parse `BackendEvent::Data`
//! chunks itself. Driving the `Pty` directly (via its `EventedReadWrite`
//! `reader()`/`writer()` methods, wrapped in `Arc<Mutex<Pty>>`) keeps the
//! Windows path on the same byte-broadcast model as Unix.
//!
//! Shell selection on Windows cascades `pwsh.exe` → `powershell.exe` →
//! `cmd.exe` (see `default_shell`). On Unix, `alacritty_terminal` resolves
//! the login shell from `passwd`/`$SHELL`.

use std::path::PathBuf;

// Imports used only by the Unix implementation.
#[cfg(unix)]
use std::{
    io::{Read, Write},
    os::fd::AsRawFd,
    thread,
    time::Duration,
};

// Shared across platforms — struct fields and the CrabPortMonitor impl use these.
use std::{
    sync::Arc,
    sync::OnceLock,
    sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering},
    time::SystemTime,
};

#[cfg(windows)]
use alacritty_terminal::tty::Pty;
#[cfg(unix)]
use alacritty_terminal::{
    event::WindowSize,
    tty::{self, Options, Pty},
};
#[cfg(unix)]
use async_broadcast::broadcast;
#[cfg(unix)]
use libc::{TIOCSWINSZ, ioctl, winsize};
// `BroadcastReceiver` is the return type of `CrabPortTerminal::subscribe`,
// which is implemented for all platforms.
use async_broadcast::Receiver as BroadcastReceiver;
use async_channel::{Sender as MpscSender, unbounded};
use parking_lot::{Mutex, RwLock};

use crate::terminal::{
    BackendEvent, CpuStats, CrabPortMonitor, CrabPortTerminal, DiskEntry, DiskStats, ExecCallback,
    ExecCancel, ExecOutput, MemoryStats, NetworkStats, RemoteMetrics, RemoteStatus,
};

// ===========================================================================
// Platform-agnostic shell selection
// ===========================================================================

/// Ensure the PTY child shell runs in a UTF-8 capable locale.
///
/// See [`PtyBackend::new`] for why this is needed: GUI-launched processes
/// on macOS don't inherit a usable `LANG` — the process starts with
/// `LANG=""` and macOS's quirky `LC_CTYPE="UTF-8"` (which is not a valid
/// POSIX locale name). The shell itself is lenient about this so input
/// parsing works, but any child program that calls `setlocale(LC_ALL, "")`
/// (`ls`, `echo`, …) rejects the bogus `LC_CTYPE`, silently falls back to
/// the `C` locale, and emits `????` for any non-ASCII byte.
///
/// Fix: if `LANG` is missing or `C`/`POSIX`, force it to `en_US.UTF-8`
/// (shipped by default on every macOS install, and a UTF-8 codeset is all
/// that's needed to correctly round-trip CJK / emoji bytes — the language
/// part of the locale doesn't restrict which characters can be displayed).
/// Also set `LC_CTYPE` to a real locale name so it stops being the bogus
/// `"UTF-8"` value. We don't try to derive a locale matching the user's
/// UI language because macOS doesn't ship script-tagged locales (e.g.
/// `zh_Hans_CN.UTF-8` doesn't exist — only `zh_CN.UTF-8`), so naive
/// conversion from BCP 47 produces names `setlocale` rejects.
///
/// If the user has explicitly set `LANG` to something real (e.g.
/// `zh_CN.UTF-8`), we respect it.
#[cfg(unix)]
fn ensure_utf8_locale() {
    // A locale is "good" if it's non-empty and not the `C` / `POSIX`
    // default (which is ASCII-only). We don't otherwise validate the name —
    // if the user set `LANG=zh_CN.UTF-8` we trust them.
    let lang_ok = std::env::var("LANG")
        .ok()
        .filter(|s| !s.is_empty() && s != "C" && s != "POSIX")
        .is_some();

    if lang_ok {
        return;
    }

    // Default to `en_US.UTF-8` — always installed on macOS, and a UTF-8
    // codeset is sufficient for correct CJK / emoji handling regardless of
    // the language part.
    // SAFETY: setting env vars is process-global but our PTY is the only
    // child we spawn, and we do so immediately after this in
    // [`PtyBackend::new`]. No other thread is reading env vars concurrently
    // at this point.
    unsafe {
        std::env::set_var("LANG", "en_US.UTF-8");
        // Overwrite the bogus `"UTF-8"` value macOS injects — a real locale
        // name is required for `setlocale` in child programs.
        std::env::set_var("LC_CTYPE", "en_US.UTF-8");
    }
}

/// Pick the default local shell for this platform, mirroring alacritty's
/// own `tty::windows::cmdline` default (which is `powershell`) plus a
/// fallback cascade through modern PowerShell Core to the legacy
/// command prompt.
///
/// - **Windows**: prefer `pwsh.exe` (PowerShell 7+, the modern Core
///   build) when installed, then `powershell.exe` (the inbox Windows
///   PowerShell 5.x that's always present on Windows 10+), then
///   `cmd.exe` as the ultimate fallback. We do NOT shell out to
///   `wt.exe` (Windows Terminal) — that's a *launcher* that opens its
///   own GUI window, not a shell that can run inside our ConPTY.
///   Alacritty's own default is `powershell`, so we match that when
///   `pwsh.exe` isn't available.
/// - **Unix**: `None` — `alacritty_terminal` already resolves the user's
///   login shell from `passwd` / `$SHELL`, which is what we want.
fn default_shell() -> Option<(String, Vec<String>)> {
    #[cfg(target_os = "windows")]
    {
        // Prefer PowerShell 7+ (`pwsh.exe`) when the user has installed
        // it — it's a noticeable upgrade over the inbox Windows
        // PowerShell (faster, cross-platform, better Unicode handling).
        // `pwsh.exe` doesn't have a single canonical install path
        // (`C:\Program Files\PowerShell\<7|6|7-preview>\pwsh.exe`),
        // so we still rely on PATH lookup for it. Most users who install
        // PowerShell 7 either let the installer add its dir to PATH, or
        // run it via `winget`/`scoop` which also adds PATH.
        if which_executable("pwsh.exe").is_some() {
            return Some(("pwsh.exe".to_string(), vec![]));
        }
        // Inbox Windows PowerShell — present at a well-known path on
        // every Windows 10+ install. Don't rely on PATH here: GUI apps
        // (especially when launched from Explorer) sometimes inherit a
        // PATH that's missing `System32\WindowsPowerShell\v1.0`, which
        // would silently demote the user to `cmd.exe`. The absolute path
        // is stable across installs and SKUs, so we check it directly
        // and pass the absolute path to alacritty's `tty::Shell`.
        const INBOX_PWSH: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        if std::path::Path::new(INBOX_PWSH).is_file() {
            return Some((INBOX_PWSH.to_string(), vec![]));
        }
        // Last resort: the legacy Windows command prompt. Also at a
        // well-known path; check it directly so we don't depend on PATH.
        const INBOX_CMD: &str = r"C:\Windows\System32\cmd.exe";
        if std::path::Path::new(INBOX_CMD).is_file() {
            return Some((INBOX_CMD.to_string(), vec![]));
        }
        // Truly nothing found — let alacritty's own default kick in
        // (it also tries to spawn `powershell` then `cmd` via PATH).
        tracing::warn!(
            "default_shell: neither pwsh.exe on PATH, inbox powershell.exe, nor cmd.exe found"
        );
        Some(("cmd.exe".to_string(), vec![]))
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Let alacritty_terminal pick the login shell from passwd/$SHELL.
        None
    }
}

/// Return `Some(())` if `program` resolves on `PATH` (or is an absolute
/// path that exists), `None` otherwise. On Windows we try the `PATHEXT`
/// extensions (`.EXE`, `.CMD`, …) only when `program` has no extension of
/// its own — appending `PATHEXT` to `"pwsh.exe"` would check non-existent
/// names like `pwsh.exe.EXE` across every `PATH` directory.
#[cfg(windows)]
fn which_executable(program: &str) -> Option<()> {
    // Absolute / relative path with a separator → check the file directly.
    if program.contains('\\') || program.contains('/') {
        return std::path::Path::new(program).is_file().then_some(());
    }
    let path = std::env::var("PATH").ok()?;
    let has_ext = std::path::Path::new(program).extension().is_some();
    if has_ext {
        for dir in path.split(';').filter(|d| !d.is_empty()) {
            if std::path::Path::new(dir).join(program).is_file() {
                return Some(());
            }
        }
        return None;
    }
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE".to_string());
    for dir in path.split(';').filter(|d| !d.is_empty()) {
        for ext in pathext.split(';').filter(|e| !e.is_empty()) {
            let candidate = std::path::Path::new(dir).join(format!("{}{}", program, ext));
            if candidate.is_file() {
                return Some(());
            }
        }
    }
    None
}

// ===========================================================================
// Global local-metrics cache — shared across all PtyBackend instances
// ===========================================================================
//
// Every local PTY pane (whether a separate tab or a split pane) collects
// the *same* host metrics — CPU, memory, disk, network are all properties
// of the machine, not of the individual shell process. Without this cache
// each `PtyBackend::metrics()` call would run its own `sysinfo::System::
// refresh_*` + `Disks::refresh` + `Networks::refresh`, which is wasteful
// (N panes → N sysinfo refreshes per second) and can cause visible
// jitter in the toolbar when the refreshes race each other.
//
// The cache is a process-global singleton: the first `PtyBackend` to call
// `metrics()` initializes it, and every subsequent `PtyBackend` reads from
// the same snapshot. The snapshot is refreshed at most once per second —
// the same cadence the old per-backend code used — so the toolbar still
// updates live, just without the duplicate work.
//
// SSH backends are unaffected: they run their own `monitor_loop` over SSH
// exec, and split panes on an SSH tab already share the parent's monitor
// state (see `SshBackend::new_channel_backend`).
struct LocalMetricsCache {
    /// Cached snapshot. Replaced atomically (via the lock) by the background
    /// collector thread — callers on the UI thread never block on `sysinfo`.
    snapshot: Arc<RwLock<RemoteMetrics>>,
    /// Monotonic epoch millis of the last completed refresh.
    last_refresh_ms: Arc<AtomicU64>,
    /// Bounded 1-slot wakeup channel for the single background collector
    /// thread. `try_send(())` coalesces bursts and never blocks the UI thread.
    wake_tx: std::sync::mpsc::SyncSender<()>,
}

impl LocalMetricsCache {
    fn new() -> Self {
        let snapshot = Arc::new(RwLock::new(RemoteMetrics::default()));
        let last_refresh_ms = Arc::new(AtomicU64::new(0));
        let (wake_tx, wake_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let snap_bg = Arc::clone(&snapshot);
        let last_bg = Arc::clone(&last_refresh_ms);
        let _ = std::thread::Builder::new()
            .name("crabport-local-metrics".to_string())
            .spawn(move || {
                // Construct `sysinfo` collectors lazily on this background
                // thread on the first wakeup. On Windows, enumerating network
                // adapters, logical disks, and initial CPU performance
                // counters can take 200–500 ms and MUST NOT run on the UI
                // thread.
                let mut sys: Option<sysinfo::System> = None;
                let mut networks: Option<sysinfo::Networks> = None;
                let mut disks: Option<sysinfo::Disks> = None;
                let mut prev_net_sent: u64 = 0;
                let mut prev_net_recv: u64 = 0;

                while wake_rx.recv().is_ok() {
                    let now = SystemTime::now()
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    if now.saturating_sub(last_bg.load(AtomicOrdering::Relaxed)) < 1000 {
                        continue;
                    }

                    let sys = sys.get_or_insert_with(sysinfo::System::new);
                    let networks =
                        networks.get_or_insert_with(sysinfo::Networks::new_with_refreshed_list);
                    let disks = disks.get_or_insert_with(sysinfo::Disks::new_with_refreshed_list);

                    sys.refresh_memory();
                    sys.refresh_cpu_usage();
                    networks.refresh(true);
                    disks.refresh(true);

                    let memory = MemoryStats {
                        total: sys.total_memory(),
                        used: sys.used_memory(),
                    };
                    let cpu = CpuStats {
                        usage_pct: sys.global_cpu_usage(),
                    };

                    let mut bytes_sent: u64 = 0;
                    let mut bytes_recv: u64 = 0;
                    for (_name, network) in networks.iter() {
                        bytes_sent += network.transmitted();
                        bytes_recv += network.received();
                    }
                    let delta_sent = bytes_sent.saturating_sub(prev_net_sent);
                    let delta_recv = bytes_recv.saturating_sub(prev_net_recv);
                    prev_net_sent = bytes_sent;
                    prev_net_recv = bytes_recv;
                    let network = NetworkStats {
                        bytes_sent: delta_sent,
                        bytes_recv: delta_recv,
                    };

                    let disk = collect_disks(disks.list());

                    *snap_bg.write() = RemoteMetrics {
                        latency_ms: None,
                        memory: Some(memory),
                        network: Some(network),
                        cpu: Some(cpu),
                        disk,
                        os_id: None,
                    };
                    last_bg.store(now, AtomicOrdering::Relaxed);
                }
            });

        Self {
            snapshot,
            last_refresh_ms,
            wake_tx,
        }
    }

    /// Return the latest cached metrics snapshot without blocking, nudging
    /// the background collector thread if the snapshot is older than 1 second.
    fn metrics(&self) -> RemoteMetrics {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let last = self.last_refresh_ms.load(AtomicOrdering::Relaxed);
        if now.saturating_sub(last) >= 1000 {
            let _ = self.wake_tx.try_send(());
        }
        self.snapshot.read().clone()
    }
}

/// Process-global local-metrics cache. Initialized on first use.
fn local_metrics_cache() -> &'static LocalMetricsCache {
    static CACHE: OnceLock<LocalMetricsCache> = OnceLock::new();
    CACHE.get_or_init(LocalMetricsCache::new)
}

// ===========================================================================
// Command enum — shared between platforms
// ===========================================================================

enum Command {
    Write(Vec<u8>),
    Resize(u16, u16),
    Close,
}

// ===========================================================================
// Disk collection helper — gather real volumes and aggregate totals
// ===========================================================================

struct RawLocalDisk {
    mount_point: String,
    name: String,
    fs_type: String,
    total: u64,
    used: u64,
}

fn is_pseudo_fs_type(fs_type: &str) -> bool {
    matches!(
        fs_type.to_ascii_lowercase().as_str(),
        "tmpfs"
            | "devtmpfs"
            | "devfs"
            | "autofs"
            | "proc"
            | "sysfs"
            | "cgroup"
            | "cgroup2"
            | "devpts"
            | "overlay"
            | "squashfs"
            | "ramfs"
            | "efivarfs"
            | "tracefs"
            | "debugfs"
            | "securityfs"
            | "mqueue"
            | "hugetlbfs"
            | "pstore"
            | "bpf"
            | "nsfs"
            | "configfs"
            | "fusectl"
            | "rpc_pipefs"
            | "nfsd"
            | "fdescfs"
            | "linprocfs"
            | "linsysfs"
            | "portal"
            | "iso9660"
            | "udf"
            | "fuse.lxcfs"
            | "fuse.portal"
            | "fuse.gvfsd-fuse"
            | "fuse.snapfuse"
    )
}

fn is_system_or_noise_mount(mount_point: &str) -> bool {
    let mp = mount_point.trim_end_matches('/');
    let mp = if mp.is_empty() { "/" } else { mp };
    mp == "/dev"
        || mp.starts_with("/dev/")
        || mp == "/proc"
        || mp.starts_with("/proc/")
        || mp == "/sys"
        || mp.starts_with("/sys/")
        || mp == "/run"
        || mp.starts_with("/run/")
        || mp.starts_with("/snap/")
        || mp == "/boot/efi"
        || mp == "/boot/firmware"
        || mp.starts_with("/System/Volumes/")
        || mp == "/Volumes/Recovery"
        || mp.starts_with("/Volumes/.timemachine")
        || mp == "/private/var/vm"
        || mp.starts_with("/Library/Developer/CoreSimulator")
        || mp.starts_with("/var/lib/docker/")
        || mp.starts_with("/var/lib/containerd/")
        || mp.starts_with("/var/lib/kubelet/")
}

fn is_primary_mount(mount_point: &str) -> bool {
    #[cfg(unix)]
    {
        mount_point == "/"
    }
    #[cfg(windows)]
    {
        if let Ok(sysroot) = std::env::var("SystemRoot") {
            let sysroot = std::path::Path::new(&sysroot);
            if let Some(sysroot_root) = sysroot.ancestors().last() {
                let norm_root = sysroot_root.to_string_lossy().to_ascii_lowercase();
                let norm_mp = mount_point
                    .trim_start_matches(r"\\?\")
                    .to_ascii_lowercase();
                return norm_mp == norm_root;
            }
        }
        mount_point
            .trim_start_matches(r"\\?\")
            .eq_ignore_ascii_case(r"C:\")
    }
    #[cfg(not(any(unix, windows)))]
    {
        mount_point == "/"
    }
}

/// Normalize, filter, deduplicate, sort, and aggregate a list of raw local
/// disk records into a [`DiskStats`] snapshot.
fn aggregate_local_disks(raw: Vec<RawLocalDisk>) -> Option<DiskStats> {
    let non_zero: Vec<RawLocalDisk> = raw.into_iter().filter(|d| d.total > 0).collect();
    if non_zero.is_empty() {
        return None;
    }

    let mut filtered: Vec<RawLocalDisk> = non_zero
        .iter()
        .filter(|d| !is_pseudo_fs_type(&d.fs_type) && !is_system_or_noise_mount(&d.mount_point))
        .map(|d| RawLocalDisk {
            mount_point: d.mount_point.clone(),
            name: d.name.clone(),
            fs_type: d.fs_type.clone(),
            total: d.total,
            used: d.used,
        })
        .collect();

    // Fallback (e.g. Docker container where `/` is an overlayfs): keep the
    // primary or largest unfiltered disk so the toolbar never loses its chip.
    if filtered.is_empty() {
        let pick = non_zero
            .iter()
            .find(|d| is_primary_mount(&d.mount_point))
            .or_else(|| non_zero.iter().max_by_key(|d| d.total))?;
        return DiskStats::from_entries(vec![DiskEntry {
            mount_point: pick.mount_point.clone(),
            name: pick.name.clone(),
            total: pick.total,
            used: pick.used,
        }]);
    }

    // Sort primary mount first, then shorter mount paths before deeper ones
    // when deduplicating shared block devices, then largest total first.
    filtered.sort_by(|a, b| {
        is_primary_mount(&b.mount_point)
            .cmp(&is_primary_mount(&a.mount_point))
            .then_with(|| a.mount_point.len().cmp(&b.mount_point.len()))
            .then_with(|| b.total.cmp(&a.total))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });

    // Deduplicate identical mount points and repeated `/dev/*` block devices
    // (bind mounts / btrfs subvolumes) so shared storage is never double-counted.
    let mut seen_mounts = std::collections::HashSet::new();
    let mut seen_devices = std::collections::HashSet::new();
    let mut entries: Vec<DiskEntry> = Vec::with_capacity(filtered.len());
    for d in filtered {
        if !seen_mounts.insert(d.mount_point.clone()) {
            continue;
        }
        if d.name.starts_with("/dev/") && !seen_devices.insert(d.name.clone()) {
            continue;
        }
        entries.push(DiskEntry {
            mount_point: d.mount_point,
            name: d.name,
            total: d.total,
            used: d.used,
        });
    }

    // Final display order: primary mount first, then remaining disks by
    // capacity descending, then mount point ascending.
    entries.sort_by(|a, b| {
        is_primary_mount(&b.mount_point)
            .cmp(&is_primary_mount(&a.mount_point))
            .then_with(|| b.total.cmp(&a.total))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });

    DiskStats::from_entries(entries)
}

/// Collect all real local volumes from `sysinfo` and compute their aggregated
/// usage alongside the per-volume breakdown for the toolbar disk popover.
fn collect_disks(disks: &[sysinfo::Disk]) -> Option<DiskStats> {
    if disks.is_empty() {
        return None;
    }
    let raw = disks
        .iter()
        .map(|d| {
            let total = d.total_space();
            let used = total.saturating_sub(d.available_space());
            let mount_point = d
                .mount_point()
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();
            let name = d.name().to_string_lossy().to_string();
            let fs_type = d.file_system().to_string_lossy().to_string();
            RawLocalDisk {
                mount_point,
                name,
                fs_type,
                total,
                used,
            }
        })
        .collect();
    aggregate_local_disks(raw)
}

// ===========================================================================
// PtyBackend — common fields
// ===========================================================================

pub struct PtyBackend {
    command_tx: MpscSender<Command>,
    event_tx: async_broadcast::Sender<BackendEvent>,
    // On Unix this is `Arc<Mutex<Pty>>` kept alive for the lifetime of the
    // backend so the writer/resize task can reach the underlying PTY.
    #[cfg(unix)]
    _pty: Arc<Mutex<Pty>>,
    // On Windows we wrap `Pty` in `Option` inside `Arc<Mutex<_>>` so explicit
    // teardown can take ownership, kill the Job Object / child process, and
    // drop the ConPTY handle immediately even if the reader thread hasn't
    // woken from its 5ms sleep yet. Without this, the reader thread held a
    // strong `Arc<Mutex<Pty>>` waiting forever for `next_child_event()`,
    // keeping PowerShell and its children alive after a tab closed.
    #[cfg(windows)]
    pty: Arc<Mutex<Option<Pty>>>,
    #[cfg(windows)]
    job: Arc<Mutex<Option<WindowsProcessJob>>>,
    #[cfg(windows)]
    closed: Arc<AtomicBool>,
    /// Inactive receiver that keeps the broadcast channel alive even when
    /// there are no active subscribers. Without holding one receiver the
    /// channel reports `Closed` to new subscribers immediately.
    _event_rx: async_broadcast::InactiveReceiver<BackendEvent>,
}

#[cfg(windows)]
struct WindowsProcessJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// Win32 job object handles are kernel objects safe to pass across threads.
#[cfg(windows)]
unsafe impl Send for WindowsProcessJob {}
#[cfg(windows)]
unsafe impl Sync for WindowsProcessJob {}

#[cfg(windows)]
impl WindowsProcessJob {
    /// Create an anonymous Windows Job Object with
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assign `child_handle` to it so
    /// closing the terminal tab (or exiting/crashing CrabPort) atomically
    /// terminates PowerShell and every descendant process it spawned.
    fn attach(child_handle: windows_sys::Win32::Foundation::HANDLE) -> Option<Self> {
        use std::{mem, ptr};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        if child_handle.is_null() {
            return None;
        }

        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
            if job.is_null() {
                tracing::warn!(
                    "conpty: CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                );
                return None;
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                tracing::warn!(
                    "conpty: SetInformationJobObject failed: {}",
                    std::io::Error::last_os_error()
                );
                CloseHandle(job);
                return None;
            }

            if AssignProcessToJobObject(job, child_handle) == 0 {
                tracing::warn!(
                    "conpty: AssignProcessToJobObject failed: {}",
                    std::io::Error::last_os_error()
                );
                CloseHandle(job);
                return None;
            }

            Some(Self { handle: job })
        }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        if !self.handle.is_null() {
            unsafe {
                TerminateJobObject(self.handle, 1);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsProcessJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
fn teardown_windows_pty(
    closed: &Arc<AtomicBool>,
    pty: &Arc<Mutex<Option<Pty>>>,
    job: &Arc<Mutex<Option<WindowsProcessJob>>>,
    event_tx: &async_broadcast::Sender<BackendEvent>,
) {
    // Idempotent: safe if invoked from both `close()` and `Drop`.
    if closed.swap(true, AtomicOrdering::AcqRel) {
        return;
    }
    let _ = event_tx.try_broadcast(BackendEvent::Closed);

    let pty_arc = Arc::clone(pty);
    let job_arc = Arc::clone(job);
    // Run process termination and `ClosePseudoConsole` on a dedicated thread
    // so closing a tab never blocks the UI thread or `smol`'s async pool.
    let _ = std::thread::Builder::new()
        .name("crabport-pty-teardown".to_string())
        .spawn(move || {
            let pty_owned = pty_arc.lock().take();

            // Terminate the child process tree BEFORE dropping `Conpty` so
            // `ClosePseudoConsole` returns immediately and no PowerShell or
            // descendant processes are left behind.
            if let Some(job_owned) = job_arc.lock().take() {
                job_owned.terminate();
                drop(job_owned);
            } else if let Some(ref pty_ref) = pty_owned {
                let handle = pty_ref.child_watcher().raw_handle();
                if !handle.is_null() {
                    unsafe {
                        windows_sys::Win32::System::Threading::TerminateProcess(handle, 1);
                    }
                }
            }

            drop(pty_owned);
        });
}

// ===========================================================================
// Unix implementation
// ===========================================================================

/// Snapshot of the foreground process running in a PTY.
#[cfg(unix)]
struct FgProcessSnapshot {
    sys: sysinfo::System,
    /// What we need from each process: cwd + command line + exe name.
    refresh: sysinfo::ProcessRefreshKind,
    /// Cached values from the last successful [`Self::probe`]. Used to
    /// detect changes without broadcasting redundant events.
    prev_cwd: Option<std::path::PathBuf>,
    prev_cmd: Option<String>,
    /// Master side of the PTY pair. `tcgetpgrp` on this fd returns the
    /// foreground process group leader.
    pty_fd: std::os::fd::RawFd,
    /// PID of the direct child (the shell we spawned). Used as a
    /// fallback when `tcgetpgrp` returns 0 (no fg pgid assigned yet).
    shell_pid: u32,
    /// When the last full probe ran. See [`Self::probe_if_due`].
    last_probe: Option<std::time::Instant>,
}

#[cfg(unix)]
impl FgProcessSnapshot {
    fn new(pty_fd: std::os::fd::RawFd, shell_pid: u32) -> Self {
        // Only ask sysinfo for the fields we actually read — cwd, cmd,
        // and exe. Skipping everything else (cpu, memory, tasks, …)
        // keeps each refresh cheap since we call it on every PTY data
        // chunk.
        let refresh = sysinfo::ProcessRefreshKind::nothing()
            .with_cwd(sysinfo::UpdateKind::Always)
            .with_cmd(sysinfo::UpdateKind::Always)
            .with_exe(sysinfo::UpdateKind::Always)
            .without_tasks();
        Self {
            sys: sysinfo::System::new(),
            refresh,
            prev_cwd: None,
            prev_cmd: None,
            pty_fd,
            shell_pid,
            last_probe: None,
        }
    }

    /// Rate-limited [`Self::probe`] for the PTY reader loop.
    ///
    /// The reader calls this for every chunk it reads, but a full probe costs
    /// a `tcgetpgrp` syscall plus a `libproc`/`/proc` lookup of the process's
    /// cwd and argv. At an 8 KiB chunk size a `cat` of a large file easily
    /// produces thousands of chunks per second, all of which would re-read
    /// the same unchanged cwd and argv — on the reader thread, so the probing
    /// also gates the PTY itself and caps throughput.
    ///
    /// The probe is therefore throttled to at most one per `MIN_INTERVAL`.
    /// That still catches shell state changes (`cd`, starting a command),
    /// because those are followed by output, and the tail of any pause always
    /// lands on a probe eventually — the change simply becomes visible within
    /// `MIN_INTERVAL` instead of instantly.
    fn probe_if_due(&mut self) -> Option<(std::path::PathBuf, String)> {
        const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
        if let Some(last) = self.last_probe
            && last.elapsed() < MIN_INTERVAL
        {
            return None;
        }
        self.last_probe = Some(std::time::Instant::now());
        self.probe()
    }

    /// Probe the current foreground process. Returns `Some((cwd, cmdline))`
    /// if the cwd or command string differs from the previous probe.
    ///
    /// Should be called whenever the PTY delivers data — that covers both
    /// `cd` (the shell redraws its prompt) and foreground command
    /// invocations (the program writes output), so no timer is needed.
    fn probe(&mut self) -> Option<(std::path::PathBuf, String)> {
        let pid = self.resolve_fg_pid()?;
        self.sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            true,
            self.refresh,
        );
        let info = self.sys.process(pid)?;

        let cwd = info.cwd().map(std::path::PathBuf::from);
        let cmdline = build_command_line(info);

        let cwd_differs = cwd.as_deref() != self.prev_cwd.as_deref();
        let cmd_differs = cmdline.as_deref() != self.prev_cmd.as_deref();

        if !cwd_differs && !cmd_differs {
            return None;
        }

        self.prev_cwd = cwd.clone();
        self.prev_cmd = cmdline.clone();

        // If sysinfo couldn't read the cwd (e.g. permission denied on
        // `/proc/<pid>/cwd`), fall back to an empty path so the title
        // still shows the command part.
        let cwd = cwd.unwrap_or_default();
        let cmdline = cmdline.unwrap_or_else(|| "sh".to_string());
        Some((cwd, cmdline))
    }

    /// Determine which PID to inspect. Prefers the foreground process
    /// group leader (via `tcgetpgrp`); falls back to the shell child
    /// if no fg pgid is set yet (e.g. during early startup).
    fn resolve_fg_pid(&self) -> Option<sysinfo::Pid> {
        let fg = unsafe { libc::tcgetpgrp(self.pty_fd) };
        if fg > 0 {
            return Some(sysinfo::Pid::from_u32(fg as u32));
        }
        if self.shell_pid > 0 {
            return Some(sysinfo::Pid::from_u32(self.shell_pid));
        }
        None
    }
}

/// Turn a `sysinfo::Process` into a human-readable command string:
/// the executable's basename followed by its arguments. For a shell
/// at rest this yields just `zsh`; for `ssh root@1.2.3.4` it yields
/// `ssh root@1.2.3.4`.
#[cfg(unix)]
fn build_command_line(proc_info: &sysinfo::Process) -> Option<String> {
    let exe_name = proc_info.name().to_str()?;
    // `cmd()` returns the full argv as `Vec<OsString>`-like. We skip
    // argv[0] (the program path / name) since we already have a cleaner
    // basename from `name()`.
    let trailing_args: Vec<&str> = proc_info
        .cmd()
        .iter()
        .skip(1)
        .filter_map(|a| a.to_str())
        .collect();
    if trailing_args.is_empty() {
        Some(exe_name.to_string())
    } else {
        Some(format!("{} {}", exe_name, trailing_args.join(" ")))
    }
}

#[cfg(unix)]
impl PtyBackend {
    pub fn new(cols: u16, rows: u16) -> std::io::Result<Self> {
        Self::new_with_cwd(cols, rows, None)
    }

    /// Spawn the local PTY with an optional working directory. `None` falls
    /// back to the current process cwd (alacritty's default); `Some(p)` is
    /// forwarded to `Options::working_directory`, which alacritty applies
    /// via `chdir` in the child's `pre_exec` hook (see
    /// `alacritty_terminal::tty::unix`). Used by the "Open in CrabPort"
    /// macOS Finder / URL-scheme entry point so a folder right-clicked in
    /// Finder opens a local terminal tab already cd'd into it.
    pub fn new_with_cwd(cols: u16, rows: u16, cwd: Option<PathBuf>) -> std::io::Result<Self> {
        let (event_tx, event_rx) = broadcast(1024);
        let _event_rx = event_rx.deactivate();
        Self::build(cols, rows, cwd, event_tx, _event_rx)
    }

    /// Construct a `PtyBackend` that broadcasts on an externally-owned
    /// channel. Used by [`PendingPtyBackend`] so subscribers attached
    /// before the PTY exists still receive events once it's up.
    pub(crate) fn new_with_event_tx(
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        event_tx: async_broadcast::Sender<BackendEvent>,
    ) -> std::io::Result<Self> {
        let _event_rx = event_tx.new_receiver().deactivate();
        Self::build(cols, rows, cwd, event_tx, _event_rx)
    }

    fn build(
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        event_tx: async_broadcast::Sender<BackendEvent>,
        _event_rx: async_broadcast::InactiveReceiver<BackendEvent>,
    ) -> std::io::Result<Self> {
        tty::setup_env();
        // alacritty's `setup_env` only sets `TERM` / `COLORTERM`. A shell
        // spawned from a GUI app (e.g. launched from Finder / Spotlight on
        // macOS) starts with `LANG=""` and macOS's bogus `LC_CTYPE="UTF-8"`
        // (not a valid POSIX locale name). The shell itself is lenient so
        // input parsing works, but any child program that calls
        // `setlocale(LC_ALL, "")` (`ls`, `echo`, …) rejects the locale and
        // falls back to `C`, emitting `????` for non-ASCII bytes.
        //
        // Force a real UTF-8 locale (`en_US.UTF-8`, shipped by default on
        // every macOS install) when the user hasn't set one. A UTF-8 codeset
        // is all that's needed to round-trip CJK / emoji — the language part
        // doesn't restrict which characters display. We respect any `LANG`
        // the user explicitly set.
        ensure_utf8_locale();
        // Use the broadly compatible `xterm-256color` terminal type. We do NOT
        // set `xterm-kitty`: remote/child tools without the kitty terminfo (and
        // tools that validate TERM, e.g. `tmux attach`) reject an unknown value
        // and fail. The kitty keyboard protocol and SGR mouse reporting are
        // negotiated independently via escape sequences, so they keep working
        // regardless of TERM. This only affects the child shell environment;
        // the GUI itself doesn't read `TERM`.
        //
        // `tty::setup_env()` (called above) already sets TERM when it is unset;
        // this extra guard only covers the degenerate `TERM=""` case so child
        // shells never see an empty TERM. Keep this block adjacent to the
        // other env setup here — mutating the process env is not thread-safe
        // while other threads may read it, so it should stay confined to the
        // one-shot backend construction path.
        if std::env::var("TERM").map(|v| v.is_empty()).unwrap_or(true) {
            unsafe {
                std::env::set_var("TERM", "xterm-256color");
            }
        }

        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: 0,
            cell_height: 0,
        };

        // Build alacritty `Options` with our default shell selection.
        // `default_shell()` returns `None` on Unix so alacritty picks the
        // login shell itself; on Windows it returns a `(program, args)`
        // tuple selecting `pwsh` → `powershell` → `cmd`.
        let mut options = Options::default();
        if let Some((program, args)) = default_shell() {
            options.shell = Some(tty::Shell::new(program, args));
        }
        // If a cwd was requested (e.g. "Open in CrabPort" from Finder),
        // pass it to alacritty. The Unix tty path `chdir`s into it in the
        // child's `pre_exec`; an invalid path is silently ignored by
        // alacritty, which is the behaviour we want (fall back to the
        // process cwd rather than failing the whole PTY).
        options.working_directory = cwd;

        let pty = Arc::new(Mutex::new(tty::new(&options, window_size, 0)?));

        let reader = pty.lock().file().try_clone()?;
        let mut writer = pty.lock().file().try_clone()?;
        // Master fd + child pid for the foreground-process snapshot
        // (Unix only). Grabbed here so the reader thread closure can
        // construct a `FgProcessSnapshot` without holding the `pty` lock.
        let master_fd = pty.lock().file().as_raw_fd();
        let child_pid = pty.lock().child().id();

        let (command_tx, command_rx) = unbounded::<Command>();

        {
            let event_tx = event_tx.clone();

            thread::spawn(move || {
                let mut reader = reader;
                let mut buf = [0u8; 8192];
                // On every PTY data chunk, probe the foreground process
                // (cwd + command line) via tcgetpgrp + sysinfo. A `cd` or
                // any foreground command causes the shell to write bytes,
                // so this fires naturally without a timer.
                let mut snapshot = FgProcessSnapshot::new(master_fd, child_pid);

                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => {
                            tracing::info!("pty reader: EOF");
                            let _ = smol::block_on(event_tx.broadcast(BackendEvent::Closed));
                            break;
                        }

                        Ok(n) => {
                            tracing::debug!("pty reader: {} bytes", n);
                            let _ = smol::block_on(event_tx.broadcast(BackendEvent::Data(
                                bytes::Bytes::copy_from_slice(&buf[..n]),
                            )));
                            if let Some((cwd, name)) = snapshot.probe_if_due() {
                                tracing::debug!("process watcher: {} in {}", name, cwd.display());
                                let _ = smol::block_on(event_tx.broadcast(
                                    BackendEvent::ProcessChanged {
                                        cwd,
                                        process_name: name,
                                    },
                                ));
                            }
                        }

                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            // Non-blocking fd has no data yet — back off and retry.
                            thread::sleep(Duration::from_millis(10));
                        }

                        Err(err) => {
                            tracing::error!("pty reader error: {}", err);
                            let _ = smol::block_on(
                                event_tx.broadcast(BackendEvent::Error(err.to_string())),
                            );
                            break;
                        }
                    }
                }
            });
        }

        {
            let pty = pty.clone();
            let event_tx = event_tx.clone();

            smol::spawn(async move {
                while let Ok(cmd) = command_rx.recv().await {
                    match cmd {
                        Command::Write(data) => {
                            let _ = writer.write_all(&data);
                            let _ = writer.flush();
                        }

                        Command::Resize(cols, rows) => {
                            let fd = pty.lock().file().as_raw_fd();

                            let ws = winsize {
                                ws_row: rows,
                                ws_col: cols,
                                ws_xpixel: 0,
                                ws_ypixel: 0,
                            };

                            unsafe {
                                ioctl(fd, TIOCSWINSZ, &ws);
                            }
                        }

                        Command::Close => {
                            // Actively terminate the child shell so its
                            // descendants (vim, top, …) get SIGHUP via
                            // the kernel's session-leader semantics.
                            // Just closing our writer fd isn't enough —
                            // the reader thread still holds a clone of the
                            // master fd, so the PTY never reaches EOF and
                            // the child never sees HUP. Sending SIGTERM
                            // (or SIGHUP) to the child's pid makes the
                            // shell exit, which in turn tears down its
                            // process group.
                            #[cfg(unix)]
                            {
                                let pid = pty.lock().child().id();
                                if pid > 0 {
                                    // SIGHUP is the canonical "terminal
                                    // hung up" signal; shells propagate
                                    // it to their jobs.
                                    unsafe {
                                        libc::kill(pid as libc::pid_t, libc::SIGHUP);
                                    }
                                }
                            }
                            #[cfg(windows)]
                            {
                                // ConPTY doesn't expose the child pid via
                                // `child()`; the pseudoconsole is torn down
                                // when the `Pty` drops, which sends the
                                // equivalent of a console close event.
                            }
                            let _ = event_tx.broadcast(BackendEvent::Closed).await;
                            break;
                        }
                    }
                }
            })
            .detach();
        }

        {
            let event_tx = event_tx.clone();
            let child_pid = pty.lock().child().id();

            thread::spawn(move || {
                unsafe {
                    let mut status: libc::c_int = 0;
                    libc::waitpid(child_pid as i32, &mut status, 0);
                }

                let _ = smol::block_on(event_tx.broadcast(BackendEvent::Closed));
            });
        }

        Ok(Self {
            _pty: pty,
            command_tx,
            event_tx,
            _event_rx,
        })
    }
}

// ===========================================================================
// Windows implementation — alacritty's ConPTY `Pty` + manual reader/writer
// ===========================================================================
//
// We use `alacritty_terminal::tty::new` to create the ConPTY + child shell,
// which gives us automatic `conpty.dll`/`OpenConsole.exe` detection (the
// Windows Terminal project's improved ConPTY host) for free — matching
// alacritty's and Zed's behavior. The shell selection (`pwsh.exe` →
// `powershell.exe` → `cmd.exe`) is handled by our `default_shell()` above.
//
// We do NOT use alacritty's `EventLoop` here, even though it exists and
// Zed uses it. The reason is architectural: our `TerminalSession` owns
// its own `Term` and parses `BackendEvent::Data` byte chunks into it
// (see `TerminalSession::start`). alacritty's `EventLoop`, by contrast,
// owns the `Pty` *and* advances bytes into a `Term` it also owns — so
// the session would never see the raw bytes and its grid would stay
// empty. Zed solves this by sharing the `Term` between the event loop
// and the renderer; we don't want to refactor `TerminalSession` to that
// model just for Windows, so instead we drive the `Pty` directly with
// the same reader-thread / writer-task / child-watcher layout the Unix
// path uses.
//
// The `Pty` on Windows doesn't expose `file()` / `child()` (the ConPTY
// reader/writer are IOCP-backed pipes, not file descriptors), so we
// access them through the `EventedReadWrite` trait's `reader()` /
// `writer()` methods. Because those take `&mut self`, we wrap the `Pty`
// in `Arc<Mutex<Pty>>` and lock it briefly for each I/O operation —
// the same approach the Unix path takes for resize. The lock is never
// held across a blocking read/write syscall that could stall the other
// side, because alacritty's Windows `UnblockedReader`/`UnblockedWriter`
// use background threads + async pipes internally, so `read()`/`write()`
// return immediately with whatever is buffered.

#[cfg(windows)]
impl PtyBackend {
    pub fn new(cols: u16, rows: u16) -> std::io::Result<Self> {
        Self::new_with_cwd(cols, rows, None)
    }

    /// Spawn the local PTY with an optional working directory. See the
    /// Unix impl of [`PtyBackend::new_with_cwd`] for the rationale
    /// (macOS Finder / URL-scheme entry point). On Windows, alacritty's
    /// ConPTY path honours `Options::working_directory` via the child
    /// process creation flags.
    pub fn new_with_cwd(cols: u16, rows: u16, cwd: Option<PathBuf>) -> std::io::Result<Self> {
        let (event_tx, event_rx) = async_broadcast::broadcast(1024);
        let _event_rx = event_rx.deactivate();
        Self::build(cols, rows, cwd, event_tx, _event_rx)
    }

    /// Construct a `PtyBackend` that broadcasts on an externally-owned
    /// channel. Used by [`PendingPtyBackend`] so subscribers attached
    /// before the PTY exists still receive events once it's up.
    pub(crate) fn new_with_event_tx(
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        event_tx: async_broadcast::Sender<BackendEvent>,
    ) -> std::io::Result<Self> {
        let _event_rx = event_tx.new_receiver().deactivate();
        Self::build(cols, rows, cwd, event_tx, _event_rx)
    }

    fn build(
        cols: u16,
        rows: u16,
        cwd: Option<PathBuf>,
        event_tx: async_broadcast::Sender<BackendEvent>,
        _event_rx: async_broadcast::InactiveReceiver<BackendEvent>,
    ) -> std::io::Result<Self> {
        use alacritty_terminal::{
            event::WindowSize,
            tty::{self, Options, Pty},
        };

        // Build alacritty `Options` with our default shell selection.
        // `default_shell()` returns `Some((program, args))` on Windows,
        // cascading `pwsh.exe` → `powershell.exe` → `cmd.exe`.
        let mut options = Options::default();
        if let Some((program, args)) = default_shell() {
            options.shell = Some(tty::Shell::new(program, args));
        }
        options.drain_on_exit = true;
        // Pass through the requested cwd (alacritty's ConPTY path honours
        // it when spawning the child).
        options.working_directory = cwd;

        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width: 0,
            cell_height: 0,
        };

        // `tty::new` on Windows calls `conpty::new`, which auto-detects
        // `conpty.dll` (Windows Terminal's improved ConPTY) and falls
        // back to the inbox Windows API. The returned `Pty` owns the
        // ConPTY handle + child process + reader/writer pipes.
        let raw_pty = tty::new(&options, window_size, 0)?;
        let job = WindowsProcessJob::attach(raw_pty.child_watcher().raw_handle());
        let pty: Arc<Mutex<Option<Pty>>> = Arc::new(Mutex::new(Some(raw_pty)));
        let job: Arc<Mutex<Option<WindowsProcessJob>>> = Arc::new(Mutex::new(job));
        let closed = Arc::new(AtomicBool::new(false));

        // Broadcast channel for backend events.
        // (Reuses the caller-provided `event_tx` — see `new_with_event_tx`.)

        // --- Reader thread: lock `pty`, call `reader().read()`, broadcast `Data` ---
        //
        // alacritty's Windows `UnblockedReader` runs a background thread
        // that drains the ConPTY conout pipe into an async `piper` pipe.
        // Our `read()` call here pulls from that pipe, so it returns
        // quickly (0 bytes if nothing is buffered yet). When we get a
        // 0-byte read we poll `next_child_event()` (set up by alacritty's
        // `ChildExitWatcher` via `RegisterWaitForSingleObject`) to detect
        // shell exit, then sleep briefly before retrying.
        //
        // `closed` + `Option<Pty>` ensure that closing a tab immediately
        // stops this thread and tears down ConPTY + PowerShell instead of
        // keeping `Arc<Mutex<Pty>>` alive forever waiting for natural exit.
        {
            let event_tx = event_tx.clone();
            let pty_for_reader = pty.clone();
            let closed_for_reader = closed.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while !closed_for_reader.load(AtomicOrdering::Acquire) {
                    let n = {
                        let mut guard = pty_for_reader.lock();
                        let Some(pty_ref) = guard.as_mut() else {
                            return;
                        };
                        use alacritty_terminal::tty::EventedReadWrite;
                        use std::io::Read;
                        match pty_ref.reader().read(&mut buf) {
                            Ok(n) => n,
                            Err(e) => {
                                if !closed_for_reader.load(AtomicOrdering::Acquire) {
                                    tracing::error!("conpty reader error: {}", e);
                                    let _ = smol::block_on(
                                        event_tx.broadcast(BackendEvent::Error(e.to_string())),
                                    );
                                    let _ = smol::block_on(event_tx.broadcast(BackendEvent::Closed));
                                }
                                return;
                            }
                        }
                    };
                    if n == 0 {
                        if closed_for_reader.load(AtomicOrdering::Acquire) {
                            return;
                        }
                        // No data buffered right now. Check if the child
                        // has exited; if so, broadcast `Closed` and exit.
                        // Otherwise back off briefly.
                        let child_exited = {
                            let mut guard = pty_for_reader.lock();
                            let Some(pty_ref) = guard.as_mut() else {
                                return;
                            };
                            use alacritty_terminal::tty::EventedPty;
                            pty_ref.next_child_event().is_some()
                        };
                        if child_exited {
                            tracing::info!("conpty reader: child exited");
                            let _ = smol::block_on(event_tx.broadcast(BackendEvent::Closed));
                            return;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    }
                    tracing::debug!("conpty reader: {} bytes", n);
                    let _ =
                        smol::block_on(event_tx.broadcast(BackendEvent::Data(
                            bytes::Bytes::copy_from_slice(&buf[..n]),
                        )));
                }
            });
        }

        // --- Command pump: writes + resizes + close → ConPTY ---
        let (command_tx, command_rx) = unbounded::<Command>();
        let pty_for_writer = pty.clone();
        let job_for_writer = job.clone();
        let closed_for_writer = closed.clone();
        let event_tx_for_writer = event_tx.clone();
        smol::spawn(async move {
            while let Ok(cmd) = command_rx.recv().await {
                match cmd {
                    Command::Write(data) => {
                        let mut guard = pty_for_writer.lock();
                        if let Some(pty_ref) = guard.as_mut() {
                            use alacritty_terminal::tty::EventedReadWrite;
                            use std::io::Write;
                            let _ = pty_ref.writer().write_all(&data);
                            let _ = pty_ref.writer().flush();
                        }
                    }
                    Command::Resize(cols, rows) => {
                        let mut guard = pty_for_writer.lock();
                        if let Some(pty_ref) = guard.as_mut() {
                            use alacritty_terminal::event::OnResize;
                            pty_ref.on_resize(WindowSize {
                                num_lines: rows,
                                num_cols: cols,
                                cell_width: 0,
                                cell_height: 0,
                            });
                        }
                    }
                    Command::Close => {
                        teardown_windows_pty(
                            &closed_for_writer,
                            &pty_for_writer,
                            &job_for_writer,
                            &event_tx_for_writer,
                        );
                        break;
                    }
                }
            }
        })
        .detach();

        Ok(Self {
            pty,
            job,
            closed,
            command_tx,
            event_tx,
            _event_rx,
        })
    }
}

// ===========================================================================
// Captured (out-of-band) command execution
// ===========================================================================

/// Run one command for a **local** session out of band: the user's shell
/// with `-c`, its output piped and captured, and a hard deadline.
///
/// This backs [`CrabPortTerminal::exec_capture`] for local PTY sessions
/// (the AI agent's implicit execution mode). It deliberately does not go
/// through the session's own shell — no cwd, alias, or job state is shared
/// with the interactive terminal, and nothing the user sees is touched;
/// callers that care about the directory prefix the command themselves.
///
/// stdin is `/dev/null`, so anything that tries to read it sees EOF
/// instead of stealing the user's input. On timeout or cancel the child is
/// killed and the output captured so far is reported with `timed_out` /
/// `cancelled` set.
#[cfg(unix)]
fn capture_via_shell(command: &str, timeout: Duration, cancel: ExecCancel, done: ExecCallback) {
    let command = command.to_string();
    // Spawn off-thread: the caller is the UI thread (a tool-card click) and
    // must not block on fork/exec, pipe reads, or the wait loop.
    thread::spawn(move || {
        // `$SHELL` is what the user's own terminal runs; `/bin/sh` is the
        // POSIX fallback (and the only thing guaranteed to exist, e.g. for
        // GUI apps whose environment never had a `$SHELL` to inherit).
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut child = match std::process::Command::new(&shell)
            .arg("-c")
            .arg(&command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                done(ExecOutput {
                    output: format!("failed to start {shell}: {err}"),
                    ..Default::default()
                });
                return;
            }
        };

        // Drain both pipes on their own threads: a command that fills the
        // stdout pipe buffer would otherwise block forever while we wait on
        // the process — and the same goes for stderr.
        fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
        }
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);

        let deadline = std::time::Instant::now() + timeout;
        let mut timed_out = false;
        let mut cancelled = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if cancel.is_cancelled() {
                        // The user ended the tool call: stop the command
                        // rather than leaving it running unobserved.
                        let _ = child.kill();
                        let _ = child.wait();
                        cancelled = true;
                        break None;
                    }
                    if std::time::Instant::now() >= deadline {
                        // Same policy as the SSH backend: stop the command
                        // rather than leaving it running unobserved.
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break None;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break None,
            }
        };

        let collect = |handle: Option<thread::JoinHandle<Vec<u8>>>| {
            String::from_utf8_lossy(
                &handle
                    .map(|h| h.join().unwrap_or_default())
                    .unwrap_or_default(),
            )
            .into_owned()
        };
        // stdout then stderr — the two pipes are read independently, so the
        // interleaving the terminal would show is not recoverable here.
        let mut output = collect(stdout);
        let err_text = collect(stderr);
        if !err_text.is_empty() {
            output.push_str(&err_text);
        }
        done(ExecOutput {
            output,
            exit_code: status.and_then(|s| s.code()).map(|code| code as u32),
            timed_out,
            cancelled,
        });
    });
}

/// Captured execution is Unix-only today: it is built on `sh -c`, and the
/// local Windows shells (PowerShell / cmd) don't share those semantics.
/// `allow_exec_capture` reports false there, so this is only a safety net.
#[cfg(not(unix))]
fn capture_via_shell(
    _command: &str,
    _timeout: std::time::Duration,
    _cancel: ExecCancel,
    done: ExecCallback,
) {
    done(ExecOutput {
        output: "captured execution is not supported on this platform".to_string(),
        ..Default::default()
    });
}

// ===========================================================================
// CrabPortTerminal impl — shared between platforms
// ===========================================================================

impl CrabPortTerminal for PtyBackend {
    fn write(&self, data: &[u8]) {
        let _ = self.command_tx.try_send(Command::Write(data.to_vec()));
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.command_tx.try_send(Command::Resize(cols, rows));
    }

    fn close(&self) {
        #[cfg(windows)]
        teardown_windows_pty(&self.closed, &self.pty, &self.job, &self.event_tx);
        let _ = self.command_tx.try_send(Command::Close);
    }

    fn subscribe(&self) -> BroadcastReceiver<BackendEvent> {
        self.event_tx.new_receiver()
    }

    fn as_monitor(&self) -> Option<&dyn CrabPortMonitor> {
        Some(self)
    }

    fn spawn_channel(&self, cols: u16, rows: u16) -> Option<std::sync::Arc<dyn CrabPortTerminal>> {
        // Local PTY: just spawn a brand-new shell process. There's no
        // "connection" to share — each pane gets its own independent PTY.
        match PtyBackend::new(cols, rows) {
            Ok(backend) => Some(std::sync::Arc::new(backend)),
            Err(e) => {
                tracing::error!("PtyBackend spawn_channel failed: {e}");
                None
            }
        }
    }

    fn refresh_history(&self) {
        let event_tx = self.event_tx.clone();
        // Reading a couple of small files is cheap; do it on a background
        // thread so we never block the UI thread on disk I/O.
        std::thread::spawn(move || {
            let cmds = read_local_shell_history();
            let _ = event_tx.try_broadcast(BackendEvent::HistoryLoaded(cmds));
        });
    }

    fn allow_exec_capture(&self) -> bool {
        cfg!(unix)
    }

    fn exec_capture(
        &self,
        command: &str,
        timeout: std::time::Duration,
        cancel: ExecCancel,
        done: ExecCallback,
    ) {
        capture_via_shell(command, timeout, cancel, done);
    }
}

// ===========================================================================
// CrabPortMonitor impl — shared between platforms
// ===========================================================================

impl CrabPortMonitor for PtyBackend {
    fn status(&self) -> RemoteStatus {
        RemoteStatus::Local
    }

    fn metrics(&self) -> RemoteMetrics {
        // All local PTY panes share a single process-global metrics cache
        // — CPU / memory / disk / network are properties of the host, not
        // of the individual shell, so there's no point in each pane
        // running its own sysinfo refresh. The cache refreshes at most
        // once per second (same cadence as before) and is thread-safe.
        // See `LocalMetricsCache` for the rationale.
        local_metrics_cache().metrics()
    }
}

impl Drop for PtyBackend {
    fn drop(&mut self) {
        // Ensure child teardown runs even if `close()` wasn't called
        // explicitly before dropping the backend. On Windows this is
        // idempotent via `self.closed.swap(true)` and runs ConPTY + Job Object
        // teardown off-thread. On Unix `Command::Close` sends `SIGHUP` to the
        // shell pid and exits the writer task.
        #[cfg(windows)]
        teardown_windows_pty(&self.closed, &self.pty, &self.job, &self.event_tx);
        let _ = self.command_tx.try_send(Command::Close);
    }
}

// ===========================================================================
// FailedPtyBackend — local-PTY fallback used when `PtyBackend::new` errors
// ===========================================================================

/// Degenerate backend used when local PTY creation fails (e.g. on a Windows
/// build without ConPTY, or on a headless host without a controlling TTY).
///
/// Instead of panicking — which would abort the whole app under the
/// `panic = abort` release profile — we surface the error through the
/// connection overlay so the user sees the message and can still open
/// remote SSH / Telnet sessions. The backend immediately reports `Closed`
/// on its first (and only) event, and writes / resizes are silently
/// dropped.
pub struct FailedPtyBackend {
    event_tx: async_broadcast::Sender<BackendEvent>,
    _event_rx: async_broadcast::InactiveReceiver<BackendEvent>,
}

impl FailedPtyBackend {
    pub fn new(message: String) -> Self {
        let (event_tx, event_rx) = async_broadcast::broadcast(16);
        let _event_rx = event_rx.deactivate();
        // Fire an `Error` (so the overlay logs it) followed by `Closed`
        // (so the session marks itself as done). Both are best-effort —
        // if no subscriber is attached yet the broadcast silently drops.
        let tx = event_tx.clone();
        std::thread::spawn(move || {
            let _ = smol::block_on(tx.broadcast(BackendEvent::Error(message)));
            let _ = smol::block_on(tx.broadcast(BackendEvent::Closed));
        });
        Self {
            event_tx,
            _event_rx,
        }
    }
}

impl CrabPortTerminal for FailedPtyBackend {
    fn write(&self, _data: &[u8]) {}
    fn resize(&self, _cols: u16, _rows: u16) {}
    fn close(&self) {}
    fn subscribe(&self) -> BroadcastReceiver<BackendEvent> {
        self.event_tx.new_receiver()
    }
    fn as_monitor(&self) -> Option<&dyn CrabPortMonitor> {
        Some(self)
    }
    fn allow_history(&self) -> bool {
        false
    }
    fn allow_snippets(&self) -> bool {
        false
    }
    fn spawn_channel(
        &self,
        _cols: u16,
        _rows: u16,
    ) -> Option<std::sync::Arc<dyn CrabPortTerminal>> {
        None
    }
}

impl CrabPortMonitor for FailedPtyBackend {
    fn status(&self) -> RemoteStatus {
        RemoteStatus::Disconnected
    }
    fn metrics(&self) -> RemoteMetrics {
        RemoteMetrics::default()
    }
}

// ===========================================================================
// PendingPtyBackend — non-blocking local PTY launcher
// ===========================================================================
//
// On Windows, `PtyBackend::new` is expensive: it calls `CreatePseudoConsole`
// + `CreateProcessW` (which spawns `pwsh.exe` / `powershell.exe`), plus
// `ChildExitWatcher::new` (which calls `RegisterWaitForSingleObject`).
// PowerShell in particular can take 200–500 ms just to reach its first
// prompt — all on the calling thread. When `TerminalView::new` is called
// on the gpui foreground (which it is, from `add_tab` / split), that
// stalls the render loop and produces a visible "hang" on the first
// local terminal of the session.
//
// `PendingPtyBackend` fixes this by returning immediately and doing the
// actual PTY construction on a background thread. It mirrors what the
// SSH / Telnet backends already do — keep the heavy lifting off the UI
// thread, broadcast status via `BackendEvent`, and let the connection
// overlay show a spinner while the work is in flight.
//
// Lifecycle:
//
// 1. `new()` — creates a broadcast channel, spawns a worker thread, and
//    returns immediately. Writes / resizes / closes issued before the
//    PTY is ready are buffered into the same command channel the real
//    `PtyBackend` will drain — they are replayed in order once the PTY
//    is up, so the user's first keystrokes are not lost.
// 2. The worker calls `PtyBackend::new_with_event_tx` (passing the
//    already-created broadcast channel) so subscribers attached before
//    the PTY existed still receive events. On success, it swaps the
//    real backend into the `OnceLock` and the buffered command channel
//    is seamlessly bridged (see `write` / `resize` / `close` below —
//    they prefer the live backend and otherwise enqueue).
// 3. On failure, the worker broadcasts `Error` + `Closed` (mirroring
//    `FailedPtyBackend`) so the tab auto-closes with a visible message
//    in the connection overlay.
//
// `as_monitor()` reports `RemoteStatus::Connecting` until the real
// backend takes over, then `Local`. This drives the connection overlay
// spinner and the "don't expand the side panel until ready" check in
// `render_content`, so the layout doesn't shift mid-launch.

/// State shared between `PendingPtyBackend` (UI thread) and the worker
/// thread that actually constructs the `PtyBackend`.
struct PendingState {
    /// The real backend once it's ready. `None` while still constructing.
    backend: OnceLock<Arc<PtyBackend>>,
    /// Buffered commands issued before the PTY was ready. Drained by the
    /// real backend's writer task once it takes over (the sender is
    /// bridged in `PtyBackend::build` via the same `command_rx`).
    command_tx: MpscSender<Command>,
    /// Broadcast channel shared with the real backend (so subscribers
    /// attached during construction receive events once it's up).
    event_tx: async_broadcast::Sender<BackendEvent>,
    /// Whether the worker has finished (success or failure). Used by
    /// `status()` to distinguish "still starting" from "started".
    done: AtomicBool,
    /// Set to `true` as soon as `PendingPtyBackend::close()` (or `Drop`) is
    /// called so a shell that finishes spawning *after* the tab was closed is
    /// terminated immediately instead of leaking as an orphan process.
    closed: AtomicBool,
}

pub struct PendingPtyBackend {
    state: Arc<PendingState>,
    _event_rx: async_broadcast::InactiveReceiver<BackendEvent>,
}

impl PendingPtyBackend {
    /// Construct a non-blocking local PTY launcher. Returns immediately;
    /// the real `PtyBackend` is built on a background thread.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::new_with_cwd(cols, rows, None)
    }

    /// Like [`new`](Self::new) but spawns the child shell in `cwd` when
    /// given. Used by the "Open in CrabPort" macOS Finder / URL-scheme
    /// entry point so the launched terminal starts in the right folder
    /// instead of the app's process cwd (which, for a GUI-launched app on
    /// macOS, is usually `/`).
    pub fn new_with_cwd(cols: u16, rows: u16, cwd: Option<PathBuf>) -> Self {
        let (event_tx, event_rx) = async_broadcast::broadcast(1024);
        let _event_rx = event_rx.deactivate();
        let (command_tx, command_rx) = unbounded::<Command>();

        let state = Arc::new(PendingState {
            backend: OnceLock::new(),
            command_tx,
            event_tx: event_tx.clone(),
            done: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        });
        let state_for_worker = state.clone();

        std::thread::spawn(move || {
            if state_for_worker.closed.load(AtomicOrdering::SeqCst) {
                state_for_worker.done.store(true, AtomicOrdering::SeqCst);
                return;
            }
            match PtyBackend::new_with_event_tx(cols, rows, cwd, state_for_worker.event_tx.clone())
            {
                Ok(backend) => {
                    if state_for_worker.closed.load(AtomicOrdering::SeqCst) {
                        backend.close();
                        drop(backend);
                        state_for_worker.done.store(true, AtomicOrdering::SeqCst);
                        return;
                    }
                    // Bridge the buffered command queue onto the real
                    // backend's writer task by forwarding any pending
                    // commands.
                    let live_tx = backend.command_tx.clone();
                    while let Ok(cmd) = command_rx.try_recv() {
                        let _ = live_tx.try_send(cmd);
                    }
                    // Install the live backend. After this point, all
                    // `write`/`resize`/`close` calls hit the real backend
                    // directly (see `PendingPtyBackend` impl).
                    let backend = Arc::new(backend);
                    let _ = state_for_worker.backend.set(Arc::clone(&backend));
                    // Close the store/load race window if `close()` ran right
                    // before `backend.set(...)`.
                    if state_for_worker.closed.load(AtomicOrdering::SeqCst) {
                        backend.close();
                        state_for_worker.done.store(true, AtomicOrdering::SeqCst);
                        return;
                    }
                    state_for_worker.done.store(true, AtomicOrdering::SeqCst);
                    // Signal readiness so the UI can stop the "Connecting"
                    // spinner immediately. Without this, the spinner pump
                    // would keep repainting at ~120 Hz until the first PTY
                    // `Data` byte arrives — on Windows PowerShell that gap
                    // can be a second or more, which makes the whole window
                    // feel sluggish even though the backend itself is
                    // already usable. The UI's wakeup listener re-reads
                    // `monitor().status()` (now `Local`) and flips the
                    // overlay to fade out.
                    let _ = state_for_worker.event_tx.try_broadcast(BackendEvent::Ready);
                    tracing::debug!("pending-pty: real backend installed");
                }
                Err(e) => {
                    tracing::error!("pending-pty: construction failed: {e}");
                    let msg = e.to_string();
                    let _ = state_for_worker
                        .event_tx
                        .try_broadcast(BackendEvent::Error(msg));
                    let _ = state_for_worker
                        .event_tx
                        .try_broadcast(BackendEvent::Closed);
                    state_for_worker.done.store(true, AtomicOrdering::SeqCst);
                }
            }
        });

        Self { state, _event_rx }
    }

    /// Helper: route a command to the live backend if it's installed, else
    /// buffer it in the pending queue. Keeps the public `write` / `resize` /
    /// `close` methods DRY.
    fn dispatch(&self, cmd: Command) {
        if let Some(backend) = self.state.backend.get() {
            // Live backend is up — send straight to its writer task.
            let _ = backend.command_tx.try_send(cmd);
        } else {
            // Still constructing — buffer. Once the worker installs the
            // real backend, it drains this queue and forwards the commands.
            let _ = self.state.command_tx.try_send(cmd);
        }
    }
}

impl CrabPortTerminal for PendingPtyBackend {
    fn write(&self, data: &[u8]) {
        self.dispatch(Command::Write(data.to_vec()));
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.dispatch(Command::Resize(cols, rows));
    }

    fn close(&self) {
        self.state.closed.store(true, AtomicOrdering::SeqCst);
        // If the real backend is up, tell it to close (which broadcasts
        // `Closed` and tears down the child process tree). Otherwise
        // broadcast `Closed` immediately; the worker thread checks `closed`
        // and kills the child if construction completes afterward.
        if let Some(backend) = self.state.backend.get() {
            backend.close();
        } else {
            let _ = self.state.event_tx.try_broadcast(BackendEvent::Closed);
        }
    }

    fn subscribe(&self) -> BroadcastReceiver<BackendEvent> {
        self.state.event_tx.new_receiver()
    }

    fn as_monitor(&self) -> Option<&dyn CrabPortMonitor> {
        Some(self)
    }

    fn spawn_channel(&self, cols: u16, rows: u16) -> Option<std::sync::Arc<dyn CrabPortTerminal>> {
        // Local PTY: each split pane gets its own independent shell. We
        // spawn another `PendingPtyBackend` so split panes also don't
        // stall the UI thread on Windows.
        Some(std::sync::Arc::new(PendingPtyBackend::new(cols, rows)))
    }

    fn refresh_history(&self) {
        // If the real backend is up, delegate to it so its event_tx is
        // used. Otherwise queue the read to happen once it's ready —
        // simplest is to spawn the read directly using our own event_tx
        // (which is shared with the real backend once it takes over).
        if let Some(backend) = self.state.backend.get() {
            backend.refresh_history();
        } else {
            let event_tx = self.state.event_tx.clone();
            std::thread::spawn(move || {
                let cmds = read_local_shell_history();
                let _ = event_tx.try_broadcast(BackendEvent::HistoryLoaded(cmds));
            });
        }
    }

    fn allow_exec_capture(&self) -> bool {
        match self.state.backend.get() {
            Some(backend) => backend.allow_exec_capture(),
            None => cfg!(unix),
        }
    }

    fn exec_capture(
        &self,
        command: &str,
        timeout: std::time::Duration,
        cancel: ExecCancel,
        done: ExecCallback,
    ) {
        // Captured execution never touches the PTY — it spawns its own
        // child — so it works even while the shell is still being
        // constructed, and while the real backend isn't installed yet.
        match self.state.backend.get() {
            Some(backend) => backend.exec_capture(command, timeout, cancel, done),
            None => capture_via_shell(command, timeout, cancel, done),
        }
    }
}

impl Drop for PendingPtyBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl CrabPortMonitor for PendingPtyBackend {
    fn status(&self) -> RemoteStatus {
        if self.state.backend.get().is_some() {
            RemoteStatus::Local
        } else if self.state.done.load(AtomicOrdering::SeqCst) {
            // Worker finished but no backend — construction failed.
            RemoteStatus::Disconnected
        } else {
            // Still constructing.
            RemoteStatus::Connecting
        }
    }

    fn metrics(&self) -> RemoteMetrics {
        // If the real backend is up, defer to its (cached) metrics. While
        // pending, return defaults — the toolbar renders "—" for missing
        // fields, which is fine for the short startup window.
        if let Some(backend) = self.state.backend.get() {
            backend.metrics()
        } else {
            RemoteMetrics::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Local shell-history reading
// ---------------------------------------------------------------------------

/// Maximum number of history entries to surface in the UI panel. Mirrors
/// the SSH-side cap so local + remote behave the same.
#[cfg(not(windows))]
const MAX_LOCAL_HISTORY: usize = 1000;

/// Read the local user's shell history file and return its commands,
/// most-recent-first.
///
/// On Unix we check `$HISTFILE` first (if set), then pick based on `$SHELL`
/// (zsh → `~/.zsh_history`, bash → `~/.bash_history`, fish →
/// `~/.local/share/fish/fish_history`). Raw bytes are read and zsh-unmetafied
/// before UTF-8 decoding so `~/.zsh_history` files containing CJK or non-ASCII
/// characters (which zsh encodes with `0x83` meta prefixes) parse reliably
/// instead of failing `fs::read_to_string`.
///
/// On Windows we read PowerShell's PSReadLine `ConsoleHost_history.txt` when
/// present.
fn read_local_shell_history() -> Vec<String> {
    #[cfg(windows)]
    {
        let Ok(appdata) = std::env::var("APPDATA") else {
            return Vec::new();
        };
        let ps_hist = std::path::PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("PowerShell")
            .join("PSReadLine")
            .join("ConsoleHost_history.txt");
        let Ok(bytes) = std::fs::read(&ps_hist) else {
            return Vec::new();
        };
        let raw = String::from_utf8_lossy(&bytes);
        let mut cmds: Vec<String> = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                cmds.push(trimmed.to_string());
            }
        }
        cmds.reverse();
        if cmds.len() > 1000 {
            cmds.truncate(1000);
        }
        return cmds;
    }
    #[cfg(not(windows))]
    {
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(histfile) = std::env::var("HISTFILE") {
            let trimmed = histfile.trim();
            if !trimmed.is_empty() {
                candidates.push(std::path::PathBuf::from(trimmed));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let home = std::path::PathBuf::from(home);
            let shell = std::env::var("SHELL").unwrap_or_default();
            if shell.contains("fish") {
                candidates.push(home.join(".local/share/fish/fish_history"));
                candidates.push(home.join(".zsh_history"));
                candidates.push(home.join(".bash_history"));
            } else if shell.contains("bash") {
                candidates.push(home.join(".bash_history"));
                candidates.push(home.join(".zsh_history"));
                candidates.push(home.join(".local/share/fish/fish_history"));
            } else {
                candidates.push(home.join(".zsh_history"));
                candidates.push(home.join(".bash_history"));
                candidates.push(home.join(".local/share/fish/fish_history"));
            }
        }

        for path in &candidates {
            if let Ok(bytes) = std::fs::read(path) {
                let is_fish = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "fish_history");
                if is_fish {
                    let raw = String::from_utf8_lossy(&bytes);
                    return parse_fish_shell_history(&raw);
                }
                let decoded = unmetafy_zsh_bytes(&bytes);
                let raw = String::from_utf8_lossy(&decoded);
                return parse_local_shell_history(&raw);
            }
        }
        Vec::new()
    }
}

/// Undo zsh's `metafy()` byte escaping (`0x83` followed by `b` → `b ^ 0x20`).
///
/// Zsh writes metafied bytes into `~/.zsh_history` whenever a command contains
/// UTF-8 sequences with bytes in `0x83..=0x9d` (common in CJK text). Plain
/// `fs::read_to_string` rejects those bytes as invalid UTF-8 and drops the
/// entire history file. For non-zsh files (plain UTF-8), `0x83` only occurs as
/// a UTF-8 continuation byte when preceded by a multi-byte lead byte — so we
/// only decode `0x83` when the input actually contains invalid UTF-8.
#[cfg(not(windows))]
fn unmetafy_zsh_bytes(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if std::str::from_utf8(bytes).is_ok() {
        return std::borrow::Cow::Borrowed(bytes);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x83 && i + 1 < bytes.len() {
            out.push(bytes[i + 1] ^ 0x20);
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Parse fish shell's YAML-like `fish_history` (`- cmd: <command>`).
#[cfg(not(windows))]
fn parse_fish_shell_history(raw: &str) -> Vec<String> {
    let mut cmds: Vec<String> = Vec::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("- cmd: ") {
            let unescaped = rest.replace("\\n", "\n").replace("\\\\", "\\");
            push_local_cmd(&mut cmds, unescaped);
        }
    }
    cmds.reverse();
    if cmds.len() > MAX_LOCAL_HISTORY {
        cmds.truncate(MAX_LOCAL_HISTORY);
    }
    cmds
}

/// Parse the contents of a local shell history file. Same logic as the
/// SSH-side parser (see `crabport_ssh::terminal::parse_shell_history`):
/// zsh extended format is `: <ts>:<dur>;<command>` with possibly multi-line
/// commands; bash is plain one-command-per-line.
#[cfg(not(windows))]
fn parse_local_shell_history(raw: &str) -> Vec<String> {
    let mut cmds: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix(':') {
            if let Some(semicolon) = rest.find(';') {
                if let Some(c) = current.take() {
                    push_local_cmd(&mut cmds, c);
                }
                current = Some(rest[semicolon + 1..].to_string());
                continue;
            }
            // Malformed meta line — fall through to plain handling.
        }
        if let Some(c) = current.as_mut() {
            c.push('\n');
            c.push_str(line);
        } else {
            push_local_cmd(&mut cmds, line.to_string());
        }
    }
    if let Some(c) = current.take() {
        push_local_cmd(&mut cmds, c);
    }
    // File is oldest-first; UI wants most-recent-first.
    cmds.reverse();
    if cmds.len() > MAX_LOCAL_HISTORY {
        cmds.truncate(MAX_LOCAL_HISTORY);
    }
    cmds
}

#[cfg(not(windows))]
fn push_local_cmd(out: &mut Vec<String>, s: String) {
    let trimmed = s.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn capture(command: &str, timeout: Duration) -> ExecOutput {
        capture_with(command, timeout, ExecCancel::default())
    }

    fn capture_with(command: &str, timeout: Duration, cancel: ExecCancel) -> ExecOutput {
        let (tx, rx) = async_channel::bounded(1);
        capture_via_shell(
            command,
            timeout,
            cancel,
            Arc::new(move |out| {
                let _ = tx.try_send(out);
            }),
        );
        smol::block_on(rx.recv()).expect("capture answers exactly once")
    }

    /// stdout and stderr both reach the caller, with the exit status — this
    /// is what the AI agent's implicit execution mode hands the model.
    #[test]
    fn capture_via_shell_collects_output_and_exit_code() {
        let out = capture("echo hello; echo oops >&2", Duration::from_secs(10));
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(0));
        assert!(out.output.contains("hello"), "{}", out.output);
        assert!(out.output.contains("oops"), "{}", out.output);
    }

    #[test]
    fn capture_via_shell_reports_nonzero_exit() {
        let out = capture("exit 3", Duration::from_secs(10));
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(3));
    }

    /// A command that outlives its deadline is killed, and whatever it had
    /// already printed still comes back with `timed_out` set.
    #[test]
    fn capture_via_shell_times_out_and_keeps_partial_output() {
        let out = capture("echo started; sleep 30", Duration::from_millis(400));
        assert!(out.timed_out);
        assert!(!out.cancelled);
        assert_eq!(out.exit_code, None);
        assert!(out.output.contains("started"), "{}", out.output);
    }

    /// Stopping a running command (the tool card's stop button) kills the
    /// child and still hands over what it had printed.
    #[test]
    fn capture_via_shell_cancels_a_running_command() {
        let cancel = ExecCancel::default();
        let stopper = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            stopper.cancel();
        });
        let out = capture_with("echo started; sleep 30", Duration::from_secs(30), cancel);
        assert!(out.cancelled);
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(out.output.contains("started"), "{}", out.output);
    }
}

#[cfg(test)]
mod disk_tests {
    use super::*;

    fn raw(mount: &str, name: &str, fs: &str, total: u64, used: u64) -> RawLocalDisk {
        RawLocalDisk {
            mount_point: mount.to_string(),
            name: name.to_string(),
            fs_type: fs.to_string(),
            total,
            used,
        }
    }

    #[test]
    fn filters_macos_apfs_siblings_and_sums_real_volumes() {
        let stats = aggregate_local_disks(vec![
            raw("/", "Macintosh HD", "apfs", 500, 270),
            raw("/System/Volumes/Data", "Data", "apfs", 500, 270),
            raw("/System/Volumes/VM", "VM", "apfs", 500, 270),
            raw("/Volumes/Recovery", "Recovery", "apfs", 500, 270),
            raw("/Volumes/SN530", "SN530", "apfs", 1000, 200),
            raw("/dev", "devfs", "devfs", 1, 1),
        ])
        .expect("aggregates");
        assert_eq!(stats.disks.len(), 2);
        assert_eq!(stats.disks[0].mount_point, "/");
        assert_eq!(stats.disks[1].mount_point, "/Volumes/SN530");
        assert_eq!(stats.total, 1500);
        assert_eq!(stats.used, 470);
    }

    #[test]
    fn dedups_repeated_block_devices_and_skips_virtual_fs() {
        let stats = aggregate_local_disks(vec![
            raw("/", "/dev/nvme0n1p2", "ext4", 200, 80),
            raw("/home", "/dev/nvme0n1p2", "ext4", 200, 80),
            raw("/run", "tmpfs", "tmpfs", 16, 1),
            raw("/data", "/dev/sda1", "xfs", 800, 120),
        ])
        .expect("aggregates");
        assert_eq!(stats.disks.len(), 2);
        assert_eq!(stats.disks[0].mount_point, "/");
        assert_eq!(stats.disks[1].mount_point, "/data");
        assert_eq!(stats.total, 1000);
        assert_eq!(stats.used, 200);
    }

    #[test]
    fn overlay_only_environment_falls_back_to_root() {
        let stats = aggregate_local_disks(vec![
            raw("/", "overlay", "overlay", 300, 90),
            raw("/dev", "tmpfs", "tmpfs", 10, 0),
        ])
        .expect("falls back");
        assert_eq!(stats.disks.len(), 1);
        assert_eq!(stats.disks[0].mount_point, "/");
        assert_eq!(stats.total, 300);
        assert_eq!(stats.used, 90);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Closing a local PTY tab on Windows must actually terminate the spawned
    /// PowerShell child process (and its Job Object tree) instead of leaving
    /// it running as an orphan.
    #[test]
    fn closing_pty_terminates_shell_process() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let backend = PtyBackend::new(80, 24).expect("spawn local Windows PTY");
        let pid = backend
            .pty
            .lock()
            .as_ref()
            .and_then(|p| p.child_watcher().pid())
            .expect("child shell pid")
            .get();

        // Open our own handle to wait on the child PID independently of the
        // ConPTY/ChildExitWatcher internals.
        let proc_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        assert!(
            !proc_handle.is_null(),
            "failed to open spawned shell process pid={pid}"
        );

        backend.close();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut exited = false;
        while Instant::now() < deadline {
            let wait = unsafe { WaitForSingleObject(proc_handle, 50) };
            if wait == WAIT_OBJECT_0 {
                exited = true;
                break;
            }
        }

        unsafe {
            CloseHandle(proc_handle);
        }

        assert!(
            exited,
            "PowerShell process (pid={pid}) was still running 5s after PtyBackend::close()"
        );
    }
}
