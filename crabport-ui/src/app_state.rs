//! Application-level shared state.
//!
//! All windows in the process share a single `AppState` via GPUI's global
//! mechanism (`cx.set_global` / `cx.global`). The main terminal window and
//! any auxiliary windows (Settings, About, ...) read/write through the same
//! `Store` handle so persistence stays consistent across windows.
//!
//! `Store` itself is `Send` but not `Sync` (rusqlite's `Connection` is not
//! `Sync`), so we wrap it in `parking_lot::Mutex`. The resulting
//! `Arc<Mutex<Store>>` is `Send + Sync` and can live in a GPUI `Global`.

use std::path::PathBuf;
use std::sync::Arc;

use fs2::FileExt;
use gpui::*;
use parking_lot::Mutex;

use crabport_core::credential::{GroupEntry, GroupKind, SnippetEntry};
use crabport_core::store::{ConnectionEvent, Store};

#[inline]
const fn group_kind_slot(kind: GroupKind) -> usize {
    match kind {
        GroupKind::Host => 0,
        GroupKind::Snippet => 1,
        GroupKind::Tunnel => 2,
    }
}

use crate::windows::AuxWindowKind;

/// Process-wide shared state, reachable from any window via
/// `cx.global::<AppState>()`.
pub struct AppState {
    /// Shared persistent store. Lock briefly around each DB call.
    pub store: Arc<Mutex<Store>>,
    /// Global built-in update controller shared between main-window toasts and
    /// the About window.
    pub updater: Entity<crate::version_check::UpdateController>,
    /// Single-instance lock file held for the process lifetime (released early
    /// right before `cx.quit()` during an in-place self-update restart).
    single_instance_lock: Mutex<Option<std::fs::File>>,
    /// In-memory cache of groups per [`GroupKind`] so collection views never
    /// hit SQLite on every render frame. Invalidated via
    /// [`AppState::invalidate_groups`] whenever groups are mutated.
    groups_cache: Mutex<[Option<Arc<Vec<GroupEntry>>>; 3]>,
    /// In-memory cache of saved snippets shared by `SnippetsView` and
    /// `SnippetsPanel`. Invalidated via [`AppState::invalidate_snippets`].
    snippets_cache: Mutex<Option<Arc<Vec<SnippetEntry>>>>,
    /// In-memory cache of connection history events for `HistoryView`.
    /// Invalidated via [`AppState::invalidate_connection_history`].
    history_cache: Mutex<Option<Arc<Vec<ConnectionEvent>>>>,
    /// Weak handle to the main [`crate::app::CrabportApp`] entity so auxiliary
    /// windows (e.g. Settings → S3 Sync) can trigger an immediate live reload
    /// of hosts, tunnels, groups, snippets, and themes after a pull/merge.
    main_app: Mutex<Option<WeakEntity<crate::app::CrabportApp>>>,
}

impl Global for AppState {}

impl AppState {
    /// Open the store at the platform data directory and register the global.
    /// Called once from `main` during app bootstrap.
    pub fn init(cx: &mut App) {
        tracing::info!("app_state: initializing store");
        let store = match Store::open() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("app_state: failed to open store: {e}");
                panic!("failed to open store: {e}");
            }
        };
        let updater = cx.new(|_| crate::version_check::UpdateController::new());
        cx.set_global(Self {
            store: Arc::new(Mutex::new(store)),
            updater,
            single_instance_lock: Mutex::new(None),
            groups_cache: Mutex::new([None, None, None]),
            snippets_cache: Mutex::new(None),
            history_cache: Mutex::new(None),
            main_app: Mutex::new(None),
        });
    }

    /// Convenience accessor. Panics if `init` was not called yet — which is a
    /// programmer error (the global is set before any window is opened).
    pub fn store(cx: &App) -> Arc<Mutex<Store>> {
        cx.global::<Self>().store.clone()
    }

    /// Return the cached group list for `kind`, loading from SQLite only on
    /// cache miss (and after [`Self::invalidate_groups`]).
    pub fn groups(kind: GroupKind, cx: &App) -> Arc<Vec<GroupEntry>> {
        let state = cx.global::<Self>();
        let slot = group_kind_slot(kind);
        if let Some(ref cached) = state.groups_cache.lock()[slot] {
            return Arc::clone(cached);
        }
        let loaded = Arc::new(state.store.lock().groups(kind).unwrap_or_default());
        state.groups_cache.lock()[slot] = Some(Arc::clone(&loaded));
        loaded
    }

    /// Clear the cached group lists so the next render reloads fresh rows from
    /// SQLite. Call after any group insert, rename, reorder, favorite toggle,
    /// or deletion.
    pub fn invalidate_groups(cx: &App) {
        *cx.global::<Self>().groups_cache.lock() = [None, None, None];
    }

    /// Return the cached snippet list, loading from SQLite only on cache miss
    /// (and after [`Self::invalidate_snippets`]).
    pub fn snippets(cx: &App) -> Arc<Vec<SnippetEntry>> {
        let state = cx.global::<Self>();
        if let Some(ref cached) = *state.snippets_cache.lock() {
            return Arc::clone(cached);
        }
        let loaded = Arc::new(state.store.lock().snippets().unwrap_or_default());
        *state.snippets_cache.lock() = Some(Arc::clone(&loaded));
        loaded
    }

    /// Clear the cached snippets list after any snippet mutation.
    pub fn invalidate_snippets(cx: &App) {
        *cx.global::<Self>().snippets_cache.lock() = None;
    }

    /// Return the cached connection history events, loading from SQLite only
    /// on cache miss (and after [`Self::invalidate_connection_history`]).
    pub fn connection_history(cx: &App) -> Arc<Vec<ConnectionEvent>> {
        let state = cx.global::<Self>();
        if let Some(ref cached) = *state.history_cache.lock() {
            return Arc::clone(cached);
        }
        let loaded = Arc::new(state.store.lock().connection_history().unwrap_or_default());
        *state.history_cache.lock() = Some(Arc::clone(&loaded));
        loaded
    }

    /// Clear the cached connection history after adding, removing, or clearing
    /// connection events.
    pub fn invalidate_connection_history(cx: &App) {
        *cx.global::<Self>().history_cache.lock() = None;
    }

    /// Drop all in-memory SQLite read caches (called when the macOS main
    /// window closes to the Dock so background memory stays minimal). They
    /// repopulate lazily from SQLite the next time a window opens.
    pub fn clear_caches(cx: &App) {
        let state = cx.global::<Self>();
        *state.groups_cache.lock() = [None, None, None];
        *state.snippets_cache.lock() = None;
        *state.history_cache.lock() = None;
    }

    /// Shared built-in updater entity.
    pub fn updater(cx: &App) -> Entity<crate::version_check::UpdateController> {
        cx.global::<Self>().updater.clone()
    }

    /// Register the live main [`crate::app::CrabportApp`] entity so auxiliary
    /// windows (such as Settings → S3 Sync) can refresh it after a pull/merge.
    pub fn set_main_app(app: WeakEntity<crate::app::CrabportApp>, cx: &App) {
        *cx.global::<Self>().main_app.lock() = Some(app);
    }

    /// Invalidate all synced caches, reload custom & active themes, and tell
    /// the main window to reload hosts & tunnels from SQLite.
    pub fn notify_sync_applied(cx: &mut App) {
        Self::invalidate_groups(cx);
        Self::invalidate_snippets(cx);
        crate::theme::refresh_catalog();
        crate::refresh_theme_with(cx);
        let main_app = cx.global::<Self>().main_app.lock().clone();
        if let Some(weak) = main_app {
            let _ = weak.update(cx, |app, cx| {
                app.reload_after_sync(cx);
            });
        }
    }

    /// Transfer ownership of the process-wide single-instance lock into
    /// `AppState` so self-update restart handoff can release it before exiting.
    pub fn set_single_instance_lock(lock: std::fs::File, cx: &App) {
        *cx.global::<Self>().single_instance_lock.lock() = Some(lock);
    }

    /// Release the single-instance lock immediately (called right before
    /// `cx.quit()` during an in-place self-update restart).
    pub fn release_single_instance_lock(cx: &App) {
        let _ = cx.global::<Self>().single_instance_lock.lock().take();
    }

    /// Open (or focus) an auxiliary window of the given kind. Idempotent for
    /// singleton windows like Settings/About.
    pub fn focus_or_open(kind: AuxWindowKind, cx: &mut App) {
        crate::windows::focus_or_open(kind, cx);
    }

    /// Acquire the process-wide single-instance lock, or exit if another
    /// instance is already running.
    ///
    /// Locks the file `{data_dir}/crabport/.single.lock` exclusively for the
    /// lifetime of this process. The lock is `try_lock` (non-blocking): if the
    /// lock is already held, the second instance prints a message and exits.
    ///
    /// The returned `File` must be kept alive (dropped after the app exits) —
    /// `fs2` releases the lock on drop, so as long as the caller holds the
    /// guard the process is the sole instance.
    ///
    /// # Exit behavior
    ///
    /// On lock failure this function terminates the process via
    /// `std::process::exit(0)`. We exit with status 0 (success) because the
    /// second launch was not a crash — another instance simply took precedence.
    ///
    /// # Why a file lock instead of a PID file
    ///
    /// A plain PID file has a race: process A crashes, PID file lingers with
    /// a stale id, process B reads it and refuses to start even though A is
    /// gone. File locks are released by the OS as soon as the process exits
    /// (even on crash / SIGKILL), so they're always correct.
    pub fn acquire_single_instance_lock() -> std::fs::File {
        let dir = crabport_core::store::default_data_dir()
            .expect("cannot determine data dir for single-instance lock");
        std::fs::create_dir_all(&dir).ok();
        let lock_path: PathBuf = dir.join(".single.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap_or_else(|e| {
                panic!(
                    "failed to open single-instance lock at {}: {e}",
                    lock_path.display()
                );
            });
        if let Err(e) = file.try_lock_exclusive() {
            // Another instance already holds the lock. Tell the user (stderr
            // — no tracing subscriber is guaranteed to be initialized at the
            // call site yet) and exit silently. On macOS the existing
            // instance's `on_reopen` handler fires when the OS routes the
            // duplicate launch to the running process, so the user gets the
            // existing window back automatically.
            eprintln!("crabport: another instance is already running ({e}).");
            std::process::exit(0);
        }
        file
    }
}
