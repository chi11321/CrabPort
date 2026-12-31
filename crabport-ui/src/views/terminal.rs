use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};
use std::time::Duration;

use alacritty_terminal::{
    grid::Dimensions,
    term::TermDamage,
    term::cell::Flags,
    vte::ansi::{Color, CursorShape, NamedColor},
};
use crabport_core::keybind::{self, KeyAction, TerminalAction};
use crabport_serial::backend::SerialBackend;
use crabport_serial::session::SerialConnectionInfo;
use crabport_ssh::CrabPortTunnel;
use crabport_ssh::backend::HostKeyInfo;
use crabport_ssh::session::SshConnectionInfo;
use crabport_telnet::backend::TelnetBackend;
use crabport_telnet::session::TelnetConnectionInfo;
use crabport_terminal::terminal::{
    CrabPortMonitor, RemoteStatus, SftpTransferBytes, SftpTransferKind, SftpTransferStage,
    TerminalSession,
};

use gpui::prelude::FluentBuilder;
use gpui::*;
use parking_lot::Mutex;
use rust_i18n::t;

use crate::app::{
    CrabPortTab, TerminalDecreaseFont, TerminalIncreaseFont, TerminalResetFont, TerminalShiftTab,
    TerminalTab,
};
use crate::color::{selection_bg, term_bg, term_cursor, term_fg};
use crate::views::terminal::color::*;
use crate::views::terminal::connection_overlay::*;
use crate::views::terminal::fonts::{TerminalMetrics, palette};
use crate::views::terminal::render_cache::{
    CellSnap, RenderCache, RowSnapshot, SharedRenderCache, hash_row,
};
use crate::views::terminal::runs::build_runs;
use crate::views::terminal::selection::*;

pub mod block_agent;
pub mod connection_overlay;
pub mod disk_popover;
pub mod search;
pub mod split;
pub mod toolbar;
pub mod blocks;

mod color;
mod fonts;
mod render_cache;
mod runs;
mod scrollbar_handle;
mod selection;

// ---- TerminalView ----

/// Cx-free handles into one terminal session, for work that must run off the
/// UI thread — the AI agent's tools. Both the session and the backend are
/// shared `Arc`s, so a snapshot taken with [`TerminalView::agent_handles`]
/// keeps working without an entity read, and keeps pointing at the session
/// that was current when it was taken.
#[derive(Clone)]
pub struct AgentTerminalHandles {
    /// The session's grid + input/output plumbing (dump, write, exec,
    /// SFTP).
    pub session: Arc<TerminalSession>,
    /// The backend itself — needed for the callback-style
    /// [`crabport_terminal::terminal::CrabPortTerminal::exec_capture`].
    pub backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
    /// The SSH connection a tunnel may borrow, when this is an SSH session.
    pub tunnel_source: Option<Arc<dyn CrabPortTunnel>>,
    /// Persisted host id, for filtering the Tunnels-page registry.
    pub host_id: Option<i64>,
    /// The pane id this view was created with (see [`TerminalView::pane_id`]).
    pub pane_id: u64,
    /// Directory the shell last reported (OSC 7 or Blocks prompt detection),
    /// as of the snapshot.
    pub cwd: Option<String>,
    /// Shared bridge into the pane's Blocks blocks (structured `terminal_read`
    /// and live block adoption for AI `terminal_run`).
    pub blocks_bridge: Arc<blocks::BlockAiBridge>,
    /// Repaint flag so out-of-band AI `terminal_run` commands wake the Blocks
    /// view immediately.
    pub needs_repaint: Arc<AtomicBool>,
}

/// Snapshot of an in-flight SFTP transfer, surfaced to the toolbar so the
/// user can see which stage (compress / transfer / decompress / cleanup)
/// is currently running and which path it's working on.
///
/// `None` on `TerminalView` means no transfer is active (either none was
/// started, or the most recent one already finished and the result has
/// been shown long enough — see [`TerminalView::clear_sftp_progress`]).
#[derive(Clone, Debug)]
pub struct SftpProgress {
    pub kind: SftpTransferKind,
    pub stage: SftpTransferStage,
    /// Short detail string emitted by the backend — typically the path of
    /// the file currently being processed.
    pub message: String,
    /// Byte-level progress for the current stage, when available. `None`
    /// for stages that don't have a meaningful byte count (e.g. remote
    /// `gzip` which runs as an opaque exec).
    pub bytes: Option<SftpTransferBytes>,
}

pub struct TerminalView {
    /// Stable per-instance id, used only for debug logging to tell apart
    /// multiple terminal panels in the same window.
    id: u64,
    session: Arc<TerminalSession>,
    /// Cloned `Arc` to the underlying backend, kept so this view can call
    /// trait methods (`sftp_rename`, `sftp_open_in_editor`, …) that
    /// `TerminalSession` doesn't yet forward. `TerminalSession` owns the
    /// backend privately; this clone is cheap and stays in sync because the
    /// only mutation point is `reconnect`, which reassigns both.
    backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
    focus_handle: FocusHandle,
    font_size: Pixels,
    line_height: Pixels,
    cell_width: Pixels,
    /// Cached (family, size) we last applied, so the render entry point can
    /// detect external config changes (e.g. from the Settings window) and
    /// recompute metrics without each tab needing an explicit notification.
    /// `None` until the first render finishes setup.
    applied_font_signature: Option<(String, f32)>,
    last_bounds: Arc<Mutex<Option<Bounds<Pixels>>>>,
    /// Last grid size (cols, rows) we actually told the PTY about.
    /// Used to throttle / debounce resizes so a layout feedback loop
    /// (e.g. opencode inside tmux) cannot oscillate the terminal size.
    last_resized_grid: Arc<Mutex<Option<(usize, usize)>>>,
    selection: Arc<Mutex<Option<Selection>>>,
    render_cache: SharedRenderCache,
    /// Set by data/status; consumed by the ~120Hz frame pump.
    needs_repaint: Arc<AtomicBool>,
    /// True while the main macOS window is closed (app parked in background).
    /// Suppresses frame-pump UI notifications until a new window re-attaches.
    in_background: Arc<AtomicBool>,
    bindings: Vec<keybind::Binding>,
    pending_paste: bool,
    pending_copy: bool,
    scroll_accumulator: f32,
    /// Latest display_offset from the alacritty grid, updated each prepaint.
    /// Used by mouse handlers to convert viewport rows to grid lines.
    display_offset: Arc<std::sync::atomic::AtomicI32>,
    /// Latest history_size from the alacritty grid, updated each prepaint.
    /// Shared with [`TerminalScrollbarHandle`] so the scrollbar widget can
    /// size / position its thumb without reading the term lock on its own.
    history_size: Arc<std::sync::atomic::AtomicI32>,
    /// Latest visible row count, updated each prepaint. Shared with the
    /// scrollbar handle.
    visible_rows: Arc<std::sync::atomic::AtomicI32>,
    /// The scrollbar handle driving the terminal's vertical scrollbar.
    /// Adapts the pixel-based `gpui_component::Scrollbar` widget to the
    /// alacritty grid's row-based scroll model. Cloned into the render
    /// closure and passed to `Scrollbar::vertical`.
    scrollbar_handle: scrollbar_handle::TerminalScrollbarHandle,
    /// Current IME marked (preedit) text, if any. Set by the platform's IME
    /// system via [`EntityInputHandler::replace_and_mark_text_in_range`] and
    /// committed (written to the PTY) via `replace_text_in_range`. Rendered
    /// inline at the cursor so the user sees live composition feedback.
    marked_text: Arc<Mutex<Option<String>>>,
    /// Latest terminal cursor bounds in window coordinates, refreshed each
    /// paint. Used by [`EntityInputHandler::bounds_for_range`] to position the
    /// IME candidate window near the cursor.
    cursor_bounds: Arc<Mutex<Bounds<Pixels>>>,
    /// Whether this terminal pane currently has keyboard focus, tracked via
    /// `on_focus`/`on_blur` listeners registered on first render. Read by the
    /// paint callback to render a solid cursor when focused vs. a hollow
    /// outline when not focused (no blinking).
    is_focused: Arc<AtomicBool>,
    /// Lazily-registered focus/blur listeners (registered on first render,
    /// where a `&mut Window` is available). Held in an `Option` so the
    /// `Subscription`s stay alive for as long as the view.
    focus_sub: Option<gpui::Subscription>,
    overlay: SharedOverlayState,
    remote_host: String,
    /// Persisted host id for command-history storage and tunnel filtering.
    /// `None` for local terminals (their history is in-memory only, not
    /// persisted, and they have no host to filter tunnels by).
    host_id: Option<i64>,
    /// Last known OS/distro slug for this host — seeded from the SQLite
    /// `hosts.os_id` cache on tab open and refreshed automatically when the
    /// live backend monitor reports a detected OS on connect.
    cached_os_id: Option<Arc<str>>,
    /// Fired when a live connection detects an OS slug that differs from the
    /// cached value so `CrabportApp` can update its in-memory host list and
    /// repaint Home cards / Tab bar.
    on_os_detected: Option<Rc<dyn Fn(i64, String, &mut App)>>,
    count: u64,
    ssh_info: Option<SshConnectionInfo>,
    telnet_info: Option<TelnetConnectionInfo>,
    serial_info: Option<SerialConnectionInfo>,
    on_backend_closed: Option<Rc<dyn Fn(&mut App)>>,
    /// Invoked exactly once per connection attempt when the attempt
    /// resolves: `(true, None)` on the first `Connected` status, or
    /// `(false, error)` when the backend errors/closes before ever
    /// connecting (`error` is `None` when the channel closed without an
    /// error message). The app uses it to record the attempt in the
    /// persistent connection history. Mirrors the `on_backend_closed`
    /// callback pattern. Reconnects fire it again (one event per attempt).
    on_connection_result: Option<Rc<dyn Fn(bool, Option<String>, &mut App)>>,
    /// Invoked when this pane receives keyboard focus, passing this pane's
    /// id. The app uses it to sync `split_trees[tab].active_pane` so splits
    /// and the toolbar follow keyboard focus, not just mouse clicks.
    on_focused: Option<Rc<dyn Fn(u64, &mut App)>>,
    /// Invoked when the user triggers a split via keyboard shortcut.
    /// Receives the split direction. The app calls `split_active_pane`.
    on_split_request: Option<Rc<dyn Fn(crate::views::terminal::split::SplitDir, &mut App)>>,
    /// Invoked when the user asks to close this pane (⌘W). The app calls
    /// `close_pane`, which collapses the split — or closes the tab when this
    /// was the last pane (#89).
    on_close_request: Option<Rc<dyn Fn(&mut App)>>,
    /// Invoked whenever the user directly types, commits IME text, or pastes
    /// bytes into this pane. Used by `CrabportApp` to broadcast input to
    /// sibling panes when tab-scoped sync input is enabled.
    on_user_input: Option<Rc<dyn Fn(&[u8], &mut App)>>,
    /// Invoked when Blocks Mode composer draft or clear actions should mirror
    /// across sibling panes while tab-scoped sync input is enabled.
    on_blocks_sync: Option<Rc<dyn Fn(blocks::BlockSyncMsg, &mut Window, &mut App)>>,
    /// Optional handler invoked when the user submits a Blocks slash command
    /// (such as `/agent <prompt>`) from the Blocks composer. Returning `true`
    /// indicates the command was handled so it is not forwarded to the shell.
    on_blocks_slash_command: Option<
        Rc<dyn Fn(u64, blocks::BlockSlashCommand, &mut Window, &mut App) -> bool>,
    >,
    /// Factory supplied by `CrabportApp` that constructs an [`AiSession`] bound
    /// to this pane's current tab, enabling inline `/agent` blocks in Blocks mode.
    ai_session_factory: Option<Rc<dyn Fn(&mut App) -> Option<crate::views::panel::ai::AiSession>>>,
    /// Last `BlockEngine::snapshot_rev` synced into `blocks_bridge` so
    /// steady-state frames skip rebuilding `plain_output()` for all blocks.
    last_blocks_bridge_rev: u64,
    /// Invoked when the user right-clicks inside the terminal pane.
    /// Receives the click position (window-relative pixels) and the pane
    /// id, so the app can show a context menu with Copy/Paste/etc. actions
    /// scoped to this pane. The app owns the `ContextMenuController` and
    /// decides which items to show — the terminal view itself doesn't know
    /// about the menu system.
    on_context_menu: Option<Rc<dyn Fn(u64, gpui::Point<gpui::Pixels>, &mut App)>>,
    /// Latest SFTP transfer progress pushed by the backend, or `None` when
    /// no transfer is in flight. Updated by the backend-event subscriber;
    /// read by the toolbar via [`Self::sftp_progress`].
    sftp_progress: Option<SftpProgress>,
    /// Invoked whenever `sftp_progress` changes, so the app (which renders
    /// the toolbar) can re-render without observing every terminal repaint.
    /// Mirrors the `on_backend_closed` callback pattern.
    on_sftp_progress_changed: Option<Rc<dyn Fn(&mut App)>>,
    /// Invoked when an SFTP transfer finishes (success or failure), so the
    /// app can surface a toast notification. Mirrors the
    /// `on_sftp_progress_changed` / `on_backend_closed` callback pattern.
    on_sftp_transfer_finished: Option<Rc<dyn Fn(SftpTransferKind, bool, String, &mut App)>>,
    /// Invoked when the shell's cwd changes (detected via OSC 7 escape
    /// sequences emitted by shell integration). The app uses this to
    /// update the tab title to reflect the live cwd. Mirrors the
    /// `on_backend_closed` callback pattern. The callback receives the
    /// pane's tab id (the `count` passed to `new`/`with_backend...`), the
    /// new cwd, and the foreground process name (e.g. `zsh`, `cargo`), so
    /// the app can find the right tab to update its title.
    on_cwd_changed: Option<Rc<dyn Fn(u64, std::path::PathBuf, String, &mut App)>>,
    /// Last cwd the shell reported (OSC 7), kept for the AI agent's tool
    /// cards — an `execute` call shows the directory it will run in — and
    /// for anything else that needs the session's location without
    /// observing the tab-title callback.
    last_cwd: Option<String>,
    /// Last foreground process name reported by the shell integration, if
    /// any (`zsh`, `cargo`, ...). Shown next to the cwd on tool cards.
    last_process: Option<String>,
    /// A `CrabPortTunnel` view of the backend, when the backend is an SSH
    /// session. Used by the Tunnels panel to start "borrowed" tunnels that
    /// reuse this tab's SSH connection instead of opening a dedicated owned
    /// session. `None` for local PTY backends.
    tunnel_source: Option<Arc<dyn crabport_ssh::CrabPortTunnel>>,
    /// Reconnect attempt counter for exponential backoff. Reset to 0 on a
    /// successful `Connected` status. Incremented each time an auto-reconnect
    /// fires, so the delay grows (1 → 2 → 4 → … → 30s cap) across repeated
    /// failures.
    reconnect_attempts: Arc<AtomicU32>,
    /// Terminal search overlay state.
    search_state: Option<Entity<gpui_component::input::InputState>>,
    /// Whether the search overlay is currently visible.
    search_visible: bool,
    /// Current search query (kept in sync with the InputState).
    search_query: String,
    /// Cached list of matches for `search_query`. Recomputed when the query
    /// changes or the terminal grid is invalidated (resize, new output
    /// that changes line count, …).
    search_matches: Vec<crabport_terminal::terminal::SearchMatch>,
    /// Index into `search_matches` of the currently-active (highlighted)
    /// match, or `None` if none is active.
    search_active: Option<usize>,
    /// When `true` in Blocks mode, the searched block renders only lines
    /// matching `search_query`.
    blocks_search_filter: bool,
    /// Specific block id currently targeted by Blocks-mode search (`None` when
    /// search is closed or running in classic terminal mode).
    blocks_search_block_id: Option<u64>,
    /// Cached Blocks-mode search hits for `search_query` inside
    /// `blocks_search_block_id`.
    blocks_search_matches: Vec<blocks::BlockSearchHit>,
    /// Active index into `blocks_search_matches`.
    blocks_search_active: Option<usize>,
    /// Last `(block_count, last_output_rev)` synced into `blocks_search_matches`
    /// so live streaming output refreshes Blocks search hits automatically.
    blocks_search_sig: (usize, u64),
    /// Generation counter for the debounced search recompute. Each keystroke
    /// bumps it; the timer task that fires afterwards only runs the search if
    /// the counter still matches, so a burst of typing produces one scan
    /// instead of one per character.
    search_debounce: u64,
    /// Blocks-style command-block mode state (blocks, composer input, history
    /// cursor, prompt-settle tracking). Active when
    /// `config.appearance.terminal.blocks_mode` is enabled and the session is
    /// not in `ALT_SCREEN`.
    blocks: blocks::BlocksState,
    /// Tracks whether the previous render showed the Blocks UI so we can hand
    /// keyboard focus cleanly between the Blocks `Input` and the raw PTY canvas
    /// whenever Blocks Mode is toggled or a TUI enters/exits `ALT_SCREEN`.
    blocks_ui_was_active: bool,
    /// Shared app tooltip controller for Blocks Mode action buttons.
    tooltip: Option<Entity<crate::components::tooltip::TooltipController>>,
    /// Shared cx-free bridge exposing Blocks blocks to the AI agent and
    /// receiving AI `terminal_run` commands as live Blocks blocks.
    blocks_bridge: Arc<blocks::BlockAiBridge>,
    /// True when this pane belongs to a multi-pane split tab (used by Blocks
    /// Mode to reserve top clearance and compact split layout).
    multi_pane: bool,
    /// Whether this pane is the active pane in its tab (always true in
    /// single-pane mode; drives Blocks Mode active/inactive split visual hierarchy).
    pane_active: bool,
    /// Whether tab-scoped Sync Input is currently enabled on this split tab.
    pane_sync_input: bool,
    /// Re-entrancy guard while mirroring a sibling pane's Blocks composer draft.
    syncing_blocks_draft: bool,
}

/// Encode a key event into the kitty keyboard protocol's `CSI u` form, or one
/// of its fixed-function-key escape sequences when the key has no Unicode
/// scalar (arrows, F-keys, …). Returns `None` for keys we cannot encode (in
/// which case the caller should fall back to the legacy IME/byte path).
///
/// `CSI u` layout: `\e[<unicode>;<mods>u`, where `mods` is the kitty modifier
/// mask (shift=1, alt=2, ctrl=4, super/cmd=8) **plus 1** — the +1 is part of
/// the protocol so that "no modifiers" is reported as `1`, not `0`.
///
/// NOTE: when the kitty keyboard protocol is active we route *every* key
/// through this encoder and bypass the IME text path. That trades away CJK
/// input-method composition under kitty-enabled TUIs (e.g. opencode), which is
/// an acceptable trade-off: those TUIs are English-first and need unambiguous
/// key reporting far more than they need an IME.
fn encode_kitty_key(keystroke: &Keystroke) -> Option<Vec<u8>> {
    let modifiers = &keystroke.modifiers;
    let mut mods = 0u8;
    if modifiers.shift {
        mods |= 1;
    }
    if modifiers.alt {
        mods |= 2;
    }
    if modifiers.control {
        mods |= 4;
    }
    // On macOS the `platform` modifier is ⌘ (Command); kitty maps it to super.
    if modifiers.platform {
        mods |= 8;
    }
    let reported = mods + 1;

    // Function / non-character keys get dedicated escape sequences.
    // `keystroke.key` uses gpui's naming ("up", "down", "enter", "f1", …).
    let seq = match keystroke.key.as_str() {
        "up" => format!("\x1b[1;{}A", reported),
        "down" => format!("\x1b[1;{}B", reported),
        "right" => format!("\x1b[1;{}C", reported),
        "left" => format!("\x1b[1;{}D", reported),
        "home" => format!("\x1b[1;{}H", reported),
        "end" => format!("\x1b[1;{}F", reported),
        "pageup" => format!("\x1b[5;{}~", reported),
        "pagedown" => format!("\x1b[6;{}~", reported),
        "insert" => format!("\x1b[2;{}~", reported),
        "delete" => format!("\x1b[3;{}~", reported),
        "f1" => format!("\x1b[1;{}P", reported),
        "f2" => format!("\x1b[1;{}Q", reported),
        "f3" => format!("\x1b[1;{}R", reported),
        "f4" => format!("\x1b[1;{}S", reported),
        "f5" => format!("\x1b[15;{}~", reported),
        "f6" => format!("\x1b[17;{}~", reported),
        "f7" => format!("\x1b[18;{}~", reported),
        "f8" => format!("\x1b[19;{}~", reported),
        "f9" => format!("\x1b[20;{}~", reported),
        "f10" => format!("\x1b[21;{}~", reported),
        "f11" => format!("\x1b[23;{}~", reported),
        "f12" => format!("\x1b[24;{}~", reported),
        _ => {
            // Character keys and the "named" control keys (enter/tab/…).
            let cp: u32 = match keystroke.key.as_str() {
                "enter" => 13,
                "tab" => 9,
                "backspace" => 127,
                "escape" => 27,
                "space" => 32,
                // Regular character: normalize ASCII letters to lowercase base
                // codepoint per the Kitty keyboard protocol spec (`shift` is
                // already encoded in `reported`).
                s if !s.is_empty() => {
                    let ch = s.chars().next()?;
                    if modifiers.shift && ch.is_ascii_uppercase() {
                        ch.to_ascii_lowercase() as u32
                    } else {
                        ch as u32
                    }
                }
                _ => return None,
            };
            format!("\x1b[{};{}u", cp, reported)
        }
    };
    Some(seq.into_bytes())
}

/// Resize the PTY grid to match the *current* canvas bounds, issuing the
/// resize only when the computed grid actually changed.
///
/// Shared by the prepaint and paint callbacks of the terminal canvas. The
/// frame pump drives repaints through `cx.notify()` without re-running
/// layout, so a bounds change that happens without a relayout would
/// otherwise leave the PTY grid stale — the prepaint-time resize alone is
/// not enough, hence the same check also runs on every painted frame.
///
/// Resizing eagerly (no debounce) is deliberate: during split-drag or panel
/// animations the bounds shrink transiently to an intermediate size, and a
/// debounce can lock the PTY grid onto that small size. Once locked, even
/// after the bounds grow back the grid stays small and text collapses to
/// the top-left corner while the surrounding (stale) frame buffer is never
/// repainted. Following bounds every frame keeps the grid in sync with what
/// is actually on screen.
///
/// Returns `true` when a resize was issued (callers use this to invalidate
/// derived caches).
fn sync_pty_grid(
    bounds: Bounds<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    last_grid: &Mutex<Option<(usize, usize)>>,
    session: &TerminalSession,
    selection: &Mutex<Option<Selection>>,
    window: &mut Window,
    view_id: u64,
) -> bool {
    // `Pixels / Pixels` yields an f32 column/row count.
    let cols = (bounds.size.width / cell_width).floor().max(2.0) as usize;
    let rows = (bounds.size.height / line_height).floor().max(1.0) as usize;

    // Guard against degenerate sizes: a 0/very small grid would shrink the
    // PTY (and a multiplexer such as tmux) to almost nothing, which looks
    // like the terminal "collapsing". This can happen if the size is
    // computed from a not-yet-laid-out view or an overlay bounds.
    if cols < 10 || rows < 4 {
        tracing::debug!(
            "[grid-sync #{}] SKIP tiny bounds {:?} (cell {}x{}, prev {:?})",
            view_id,
            bounds.size,
            cell_width,
            line_height,
            *last_grid.lock()
        );
        return false;
    }

    let prev_grid = *last_grid.lock();
    let grid_changed = match prev_grid {
        Some((lc, lr)) => lc != cols || lr != rows,
        None => true,
    };
    if !grid_changed {
        return false;
    }

    session.resize(cols as u16, rows as u16);
    *selection.lock() = None;
    *last_grid.lock() = Some((cols, rows));

    // Force the whole window to repaint on the next frame. Without this,
    // when the canvas bounds shrink (e.g. opencode exits its TUI and the
    // grid collapses) GPUI only repaints the new, smaller dirty rectangle —
    // the pixels that used to sit in the now-vacated region are never
    // cleared and stay as stale residue until the user manually resizes the
    // window. Refreshing the window marks it fully dirty so the surrounding
    // area repaints and the ghost is gone.
    window.refresh();
    tracing::debug!(
        "[grid-sync #{}] {}x{} (bounds {:?}, cell {}x{}, prev {:?})",
        view_id,
        cols,
        rows,
        bounds.size,
        cell_width,
        line_height,
        prev_grid
    );
    true
}

impl TerminalView {
    pub fn new(count: u64, cx: &mut Context<Self>) -> Self {
        Self::new_with_cwd(count, None, cx)
    }

    /// Like [`new`](Self::new) but spawns the local PTY child shell in
    /// `cwd` when given. Used by the macOS "Open in CrabPort" entry
    /// point (Finder folder right-click / `crabport://` URL scheme) so
    /// the terminal tab opens already cd'd into the user-selected
    /// folder, instead of the GUI app's default cwd (`/` on macOS).
    /// `None` is equivalent to [`new`](Self::new).
    pub fn new_with_cwd(count: u64, cwd: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        let cols: usize = 80;
        let rows: usize = 24;
        // Local PTY creation must stay off the UI thread: on Windows,
        // `PtyBackend::new_with_cwd` synchronously runs `CreatePseudoConsole`
        // + `CreateProcessW` (spawning `pwsh.exe` / `powershell.exe`), which
        // takes 200–500 ms and would freeze the whole window. We use
        // `PendingPtyBackend`, which returns immediately and constructs the
        // real `PtyBackend` on a worker thread. Construction failures are
        // surfaced by the worker itself (it broadcasts `Error` + `Closed` and
        // flips `status()` to `Disconnected`), so the UI's connection overlay
        // still shows the error without any synchronous fallback here.
        let backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal> = Arc::new(
            crabport_terminal::pty::PendingPtyBackend::new_with_cwd(cols as u16, rows as u16, cwd),
        );
        // Local terminal: empty host label, no persisted host id, a fresh
        // overlay (drives the PTY-startup spinner), and no connection info.
        Self::with_backend_and_host_and_overlay(
            backend,
            cols,
            rows,
            String::new(),
            None,
            Arc::new(Mutex::new(ConnectionOverlayState::new())),
            None,
            None,
            None,
            count,
            cx,
        )
    }

    pub fn with_backend_and_host_and_overlay(
        backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
        cols: usize,
        rows: usize,
        host: String,
        host_id: Option<i64>,
        overlay: SharedOverlayState,
        ssh_info: Option<SshConnectionInfo>,
        telnet_info: Option<TelnetConnectionInfo>,
        serial_info: Option<SerialConnectionInfo>,
        count: u64,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_backend_and_host_and_overlay_and_history(
            backend,
            cols,
            rows,
            host,
            host_id,
            overlay,
            ssh_info,
            telnet_info,
            serial_info,
            count,
            None,
            cx,
        )
    }

    /// Like [`with_backend_and_host_and_overlay`] but optionally shares the
    /// command-history buffer with another pane. Used when splitting a
    /// terminal so all panes of the same tab see the same history.
    ///
    /// `shared_history` = `None` creates a fresh history (first pane of a
    /// tab); `Some(arc)` reuses the source pane's history (split panes). The
    /// Store-backed persistence callback is wired in both cases so commands
    /// captured in any pane still land in the DB; pre-seeding from the Store
    /// is skipped when sharing (the source pane already did it).
    pub fn with_backend_and_host_and_overlay_and_history(
        backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
        cols: usize,
        rows: usize,
        host: String,
        host_id: Option<i64>,
        overlay: SharedOverlayState,
        ssh_info: Option<SshConnectionInfo>,
        telnet_info: Option<TelnetConnectionInfo>,
        serial_info: Option<SerialConnectionInfo>,
        count: u64,
        shared_history: Option<Arc<parking_lot::Mutex<std::collections::VecDeque<String>>>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // Font size, line height, and cell width are derived from the
        // persisted terminal font settings (`[appearance.terminal]`). The
        // cell width is measured from the configured font so the monospace
        // grid stays aligned across family/size changes. See
        // [`TerminalMetrics::from_config`].
        let metrics = TerminalMetrics::from_config(cx);
        let font_size = metrics.font_size;
        let line_height = metrics.line_height;
        let cell_width = metrics.cell_width;

        let is_shared = shared_history.is_some();
        let session = if let Some(hist) = shared_history {
            Arc::new(TerminalSession::new_with_shared_history(
                backend.clone(),
                cols,
                rows,
                hist,
            ))
        } else {
            Arc::new(TerminalSession::new(backend.clone(), cols, rows))
        };
        session.start();

        // NOTE: kitty keyboard protocol is *not* enabled unconditionally here.
        // Doing so makes plain shells (bash/zsh) mis-parse `CSI u` sequences as
        // garbage. Instead, `TerminalSession` negotiates on demand: when the
        // program (e.g. a TUI like opencode/Ink) sends a kitty keyboard request
        // (`\e[>u` / `\e[?u`), the session enables `CSI u` input encoding and
        // focus events for that session only.

        // Pre-seed the in-memory command-history buffer from the Store so
        // the History panel has something to show before the first TTY
        // history-file read lands. We still install a command-capture
        // callback, but the capture path is now the Enter-byte-triggered
        // *grid read-back* in [`TerminalSession::snapshot_command_from_grid`]
        // — it reads the rendered prompt line from the alacritty grid
        // instead of byte-streaming the user's keystrokes, so prompts like
        // `sudo -i` never leak the typed password into the command list
        // (issue #69). Local terminals (host_id = None) keep history
        // in-memory only.
        //
        // When sharing history (split panes), skip the Store pre-seed — the
        // source pane already populated the shared buffer, and re-seeding
        // would clobber it with a stale snapshot.
        if let Some(hid) = host_id {
            let store = crate::app_state::AppState::store(cx);
            // Only pre-seed for the first pane (no shared history).
            if !is_shared {
                if let Ok(cmds) = store.lock().commands_for_host(hid) {
                    let mut history = std::collections::VecDeque::new();
                    for c in cmds {
                        history.push_back(c);
                    }
                    *session.command_history_deque() = history;
                }
            }
            // `store` is `Arc<Mutex<Store>>` — clone for the callback so
            // the original binding stays usable above.
            let store_for_cb = store.clone();
            session.set_on_command(Some(std::sync::Arc::new(move |cmd: &str| {
                let _ = store_for_cb.lock().add_command(hid, cmd);
            })));
        }

        let needs_repaint = Arc::new(AtomicBool::new(true));
        let in_background = Arc::new(AtomicBool::new(false));
        // `is_focused` is created here (rather than only in the struct
        // literal) so it can be captured by the paint closure. Read to render
        // a solid cursor when focused vs. a hollow outline when not focused.
        let is_focused = Arc::new(AtomicBool::new(false));

        // Per-attempt listener tasks (backend events, wakeup/status,
        // overlay fade-out) — one fresh set per connection attempt — plus
        // the constructor-only ~120 Hz frame pump, which survives
        // reconnects and is therefore spawned exactly once here.
        Self::spawn_backend_listeners(&session, &overlay, &needs_repaint, cx);
        Self::spawn_frame_pump(&overlay, &needs_repaint, &in_background, cx);

        // Shared atomics for the terminal grid scroll state. These are kept
        // fresh by the prepaint loop (`display_offset_atomic`, …) and are also
        // handed to the scrollbar handle so the `gpui_component::Scrollbar`
        // widget can compute thumb size/position without taking the term lock.
        let display_offset = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let history_size = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let visible_rows = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let scrollbar_handle = scrollbar_handle::TerminalScrollbarHandle::new_from_atomics(
            session.clone(),
            display_offset.clone(),
            history_size.clone(),
            visible_rows.clone(),
        );

        Self {
            id: count,
            session,
            backend,
            focus_handle,
            font_size,
            line_height,
            cell_width,
            applied_font_signature: None,
            last_bounds: Arc::new(Mutex::new(None)),
            last_resized_grid: Arc::new(Mutex::new(None)),
            selection: Arc::new(Mutex::new(None)),
            render_cache: Arc::new(Mutex::new(RenderCache::default())),
            needs_repaint,
            in_background,
            bindings: keybind::default_bindings(),
            pending_paste: false,
            pending_copy: false,
            scroll_accumulator: 0.0,
            display_offset,
            history_size,
            visible_rows,
            scrollbar_handle,
            marked_text: Arc::new(Mutex::new(None)),
            cursor_bounds: Arc::new(Mutex::new(Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(0.0), px(0.0)),
            ))),
            is_focused,
            focus_sub: None,
            overlay,
            remote_host: host,
            host_id,
            count,
            ssh_info,
            telnet_info,
            serial_info,
            on_backend_closed: None,
            on_connection_result: None,
            cached_os_id: None,
            on_os_detected: None,
            on_focused: None,
            on_split_request: None,
            on_close_request: None,
            on_user_input: None,
            on_blocks_sync: None,
            on_blocks_slash_command: None,
            ai_session_factory: None,
            last_blocks_bridge_rev: u64::MAX,
            on_context_menu: None,
            sftp_progress: None,
            on_sftp_progress_changed: None,
            on_sftp_transfer_finished: None,
            on_cwd_changed: None,
            last_cwd: None,
            last_process: None,
            reconnect_attempts: Arc::new(AtomicU32::new(0)),
            tunnel_source: None,
            search_state: None,
            search_visible: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_active: None,
            blocks_search_filter: false,
            blocks_search_block_id: None,
            blocks_search_matches: Vec::new(),
            blocks_search_active: None,
            blocks_search_sig: (0, 0),
            search_debounce: 0,
            blocks: blocks::BlocksState::new(),
            blocks_ui_was_active: false,
            tooltip: None,
            blocks_bridge: Arc::new(blocks::BlockAiBridge::new()),
            multi_pane: false,
            pane_active: true,
            pane_sync_input: false,
            syncing_blocks_draft: false,
        }
    }

    /// Spawn the per-connection-attempt listener tasks for `session`: the
    /// backend error/close event loop, the wakeup/status loop, and the
    /// overlay fade-out watcher. Called by the constructor and by
    /// [`Self::reconnect`] — each connection attempt gets its own set of
    /// listeners (the previous attempt's loops exit once their session's
    /// channels close).
    ///
    /// Allocates a fresh `conn_recorded` once-flag per call so each attempt
    /// records exactly one connection-history event.
    ///
    /// The ~120 Hz frame pump is deliberately NOT spawned here: it polls
    /// the view's shared `overlay` / `needs_repaint` handles, which stay
    /// the same across reconnects, so the constructor spawns it exactly
    /// once via [`Self::spawn_frame_pump`] — re-spawning per reconnect
    /// would leak one timer task per attempt.
    fn spawn_backend_listeners(
        session: &Arc<TerminalSession>,
        overlay: &SharedOverlayState,
        needs_repaint: &Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        // Once-flag for this connection attempt's history event: flipped by
        // whichever listener resolves the attempt first (wakeup loop on
        // `Connected`, backend-event loop on error/close before that).
        let conn_recorded = Arc::new(AtomicBool::new(false));

        // The fade watcher below waits on its own receiver for the same
        // wakeups the status listener consumes (each subscriber sees every
        // broadcast). `try_broadcast` never blocks on a lagging receiver, so
        // simply replacing the message is fine.
        let session_wakeup = session.subscribe_wakeup();

        // Backend error/close events.
        let mut event_rx = session.subscribe_backend();
        let overlay_c = overlay.clone();
        let entity = cx.entity().downgrade();
        let conn_recorded_ev = conn_recorded.clone();
        // Captured for the auto-reconnect stale-session guard inside the
        // `Closed` arm — this is the session this listener set belongs to, so
        // a later `Arc::ptr_eq` against `view.session` detects manual
        // reconnects (which swap in a fresh session) and aborts the pending
        // auto-reconnect.
        let session_for_reconnect = session.clone();
        cx.spawn(async move |_this, cx| {
            while let Ok(event) = event_rx.recv().await {
                match event {
                    crabport_terminal::terminal::BackendEvent::Error(err) => {
                        overlay_c.lock().log(ConnectionLogLevel::Error, err.clone());
                        let _ = entity.update(cx, |this, cx| {
                            // An error before the first `Connected` means the
                            // attempt failed — record it. Post-connect errors
                            // are no-ops here (the flag is already set).
                            this.fire_connection_result(
                                &conn_recorded_ev,
                                false,
                                Some(err.clone()),
                                cx,
                            );
                            cx.notify();
                        });
                    }
                    crabport_terminal::terminal::BackendEvent::Closed => {
                        let entity_for_reconnect = entity.clone();
                        let _ = entity.update(cx, |this, cx| {
                            // A close before the first `Connected` (and with
                            // no prior error) is a silent connect failure.
                            this.fire_connection_result(&conn_recorded_ev, false, None, cx);
                            if let Some(ref cb) = this.on_backend_closed {
                                let cb = cb.clone();
                                cx.defer(move |cx| cb(cx));
                            } else {
                                this.overlay
                                    .lock()
                                    .log(ConnectionLogLevel::Warning, "Connection closed");
                            }
                            cx.notify();

                            // Auto-reconnect on an unexpected mid-session
                            // drop (config-gated). We only fire when the
                            // overlay status was still `Connected` at close
                            // time — a close while `Connecting` is a connect
                            // failure (don't loop), and a user-initiated tab
                            // close is caught by the `WeakEntity` going stale
                            // during the backoff window. The `Arc::ptr_eq`
                            // guard inside the spawned task also aborts if the
                            // user manually reconnected (replacing
                            // `this.session`) while we were waiting.
                            if crabport_core::config::snapshot()
                                .appearance
                                .terminal
                                .auto_reconnect
                            {
                                let was_connected =
                                    this.overlay.lock().status == RemoteStatus::Connected;
                                if was_connected {
                                    let attempts = this.reconnect_attempts.clone();
                                    let overlay_for_reconnect = this.overlay.clone();
                                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                                    // Exponential backoff: 1, 2, 4, 8, 16, 30,
                                    // 30, … (cap at 30s). `n.min(5)` avoids a
                                    // shift overflow panic on pathological
                                    // consecutive-failure counts.
                                    let delay_secs = (1u64 << n.min(5)).min(30);
                                    let session_ref = session_for_reconnect.clone();
                                    cx.spawn(async move |_this, cx| {
                                        overlay_for_reconnect.lock().log(
                                            ConnectionLogLevel::Info,
                                            format!("Reconnecting in {delay_secs}s..."),
                                        );
                                        smol::Timer::after(std::time::Duration::from_secs(
                                            delay_secs,
                                        ))
                                        .await;
                                        let _ = entity_for_reconnect.update(cx, |view, cx| {
                                            // Guard: don't reconnect if the
                                            // session was replaced (manual
                                            // reconnect) or the view is gone.
                                            if !Arc::ptr_eq(&session_ref, &view.session) {
                                                return;
                                            }
                                            view.reconnect(cx);
                                        });
                                    })
                                    .detach();
                                }
                            }
                        });
                    }
                    crabport_terminal::terminal::BackendEvent::SftpTransferFinished {
                        kind,
                        success,
                        message,
                    } => {
                        // Surface transfer results in the connection overlay
                        // so the user gets feedback. A richer toast / status
                        // bar can be added later without changing the backend.
                        let level = if success {
                            ConnectionLogLevel::Info
                        } else {
                            ConnectionLogLevel::Error
                        };
                        let prefix = match kind {
                            crabport_terminal::terminal::SftpTransferKind::Download => "Download",
                            crabport_terminal::terminal::SftpTransferKind::Upload => "Upload",
                            crabport_terminal::terminal::SftpTransferKind::Rename => "Rename",
                            crabport_terminal::terminal::SftpTransferKind::Edit => "Edit",
                            crabport_terminal::terminal::SftpTransferKind::Delete => "Delete",
                            crabport_terminal::terminal::SftpTransferKind::Mkdir => "Mkdir",
                            crabport_terminal::terminal::SftpTransferKind::Navigate => "Navigate",
                        };
                        overlay_c.lock().log(level, format!("{prefix}: {message}"));
                        // Clear the live progress indicator — the transfer
                        // is done (success or failure). The toolbar will
                        // re-render without the progress chip on the next
                        // frame.
                        let _ = entity.update(cx, |this, cx| {
                            this.sftp_progress = None;
                            // Auto-refresh the SFTP listing on success so
                            // uploads/deletes are reflected immediately
                            // without the user clicking the refresh button.
                            // Downloads don't change the remote dir, but
                            // re-navigating is cheap and harmless.
                            if success {
                                if let Some(cwd) = this
                                    .session
                                    .sftp_cwd()
                                    .as_ref()
                                    .map(|c| c.as_str().to_string())
                                {
                                    this.session.sftp_navigate(&cwd);
                                }
                            }
                            let cb = this.on_sftp_progress_changed.clone();
                            let cb_kind = kind;
                            let cb_success = success;
                            let cb_message = message.clone();
                            let finished_cb = this.on_sftp_transfer_finished.clone();
                            cx.notify();
                            if let Some(cb) = cb {
                                cx.defer(move |cx| cb(cx));
                            }
                            if let Some(cb) = finished_cb {
                                cx.defer(move |cx| cb(cb_kind, cb_success, cb_message, cx));
                            }
                        });
                    }
                    crabport_terminal::terminal::BackendEvent::SftpTransferProgress {
                        kind,
                        stage,
                        message,
                        bytes,
                    } => {
                        // Update the live progress snapshot read by the
                        // toolbar. We don't log to the connection overlay
                        // here — the toolbar is the dedicated surface for
                        // in-flight progress, and double-logging would
                        // spam the overlay with one entry per stage.
                        let _ = entity.update(cx, |this, cx| {
                            this.sftp_progress = Some(SftpProgress {
                                kind,
                                stage,
                                message,
                                bytes,
                            });
                            let cb = this.on_sftp_progress_changed.clone();
                            cx.notify();
                            if let Some(cb) = cb {
                                cx.defer(move |cx| cb(cx));
                            }
                        });
                    }
                    crabport_terminal::terminal::BackendEvent::Data(_) => {}
                    crabport_terminal::terminal::BackendEvent::HistoryLoaded(_) => {
                        // The session's `start` loop already merged the
                        // loaded commands into `command_history`. Repaint
                        // so the History panel picks up the new list.
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    }
                    crabport_terminal::terminal::BackendEvent::ProcessChanged {
                        cwd,
                        process_name,
                    } => {
                        // Foreground process changed (cwd and/or name).
                        // Forward to the app so it can update the tab title,
                        // and remember it here: the AI agent's tool cards show
                        // the directory a command is about to run in.
                        let process_name_for_store = process_name.clone();
                        let _ = entity.update(cx, |this, cx| {
                            this.last_cwd = Some(cwd.display().to_string());
                            this.last_process = Some(process_name_for_store);
                            let cb = this.on_cwd_changed.clone();
                            let tab_id = this.count;
                            if let Some(cb) = cb {
                                cx.defer(move |cx| cb(tab_id, cwd, process_name, cx));
                            }
                        });
                    }
                    crabport_terminal::terminal::BackendEvent::Ready => {
                        // The backend finished async construction
                        // (`PendingPtyBackend` installed the real
                        // `PtyBackend`). The wakeup listener below re-reads
                        // `monitor().status()` and flips the overlay out of
                        // the "Connecting" spinner, so nothing to do here
                        // but repaint so the fade-out kicks in immediately.
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    }
                }
            }
        })
        .detach();

        // Wakeup listener: only mark dirty (+ reflect status into overlay).
        let mut wakeup_rx = session.subscribe_wakeup();
        let dirty_wk = needs_repaint.clone();
        let status_entity = cx.entity().downgrade();
        // Fires `refresh_history` once the backend reports Connected / Local
        // so the History panel is seeded from the TTY history file instead
        // of only from session-captured commands. One-shot — subsequent
        // refreshes are user-triggered via the History panel's refresh button.
        let history_refreshed = Arc::new(AtomicBool::new(false));
        let history_refreshed_wk = history_refreshed.clone();
        let session_for_refresh = session.clone();
        let conn_recorded_wk = conn_recorded.clone();
        cx.spawn(async move |_this, cx| {
            while let Ok(()) = wakeup_rx.recv().await {
                let _ = status_entity.update(cx, |this, cx| {
                    // A reconnect swaps `this.session` for a fresh one; this
                    // loop belongs to a single attempt. Once superseded, go
                    // inert (the loop exits for good when its own wakeup
                    // channel closes) so a stale attempt can't mirror status
                    // into the shared overlay, re-resolve the connection
                    // result, or refresh history on a dead session.
                    if !Arc::ptr_eq(&session_for_refresh, &this.session) {
                        return;
                    }
                    if let Some(m) = this.session.monitor() {
                        if let Some(live_os) = m.metrics().os_id
                            && this.cached_os_id.as_deref() != Some(live_os.as_ref())
                        {
                            this.cached_os_id = Some(live_os.clone());
                            if let Some(hid) = this.host_id {
                                let _ = crate::app_state::AppState::store(cx)
                                    .lock()
                                    .update_host_os_id(hid, &live_os);
                                if let Some(cb) = this.on_os_detected.clone() {
                                    cb(hid, live_os.to_string(), cx);
                                }
                            }
                            cx.notify();
                        }
                        let new_status = m.status();
                        let mut ov = this.overlay.lock();
                        if new_status != ov.status {
                            ov.update_status(new_status, &this.remote_host);
                            // First `Connected` resolves the attempt as a
                            // success in the connection history.
                            if new_status == RemoteStatus::Connected {
                                this.reconnect_attempts.store(0, Ordering::SeqCst);
                                this.fire_connection_result(&conn_recorded_wk, true, None, cx);
                                // Force a window-size sync right after the PTY is
                                // up. The initial PTY was allocated at a default
                                // size (80x24) before the grid was measured, so a
                                // program like tmux that lays out its panes from
                                // the PTY size would otherwise render truncated
                                // and never refresh.
                                //
                                // IMPORTANT: do NOT snap the grid to
                                // `last_bounds` here. This callback runs on a
                                // spawned async task, and for an SSH connection
                                // the round-trip delay means the window may not
                                // have been laid out (or `last_bounds` may still
                                // hold a stale/transitional value) by the time we
                                // get here. Snapping to that value would lock the
                                // PTY grid at the wrong size, and since the layout
                                // would then never change again the terminal would
                                // stay shrunk in the top-left corner until the user
                                // manually resizes the window.
                                //
                                // Instead we just invalidate the recorded grid
                                // size. The per-frame resize sync in `paint` (and
                                // `prepaint`) will then re-measure the *current*
                                // real bounds on the next painted frame and resize
                                // to that — self-correcting once layout is stable.
                                *this.last_resized_grid.lock() = None;
                                tracing::debug!(
                                    "post-connect #{}: invalidated last_resized_grid, will re-sync to real bounds next frame (last_bounds was {:?})",
                                    this.id, *this.last_bounds.lock()
                                );
                            }
                            // Trigger an initial TTY-history read when the
                            // connection first reaches a ready state.
                            if !history_refreshed_wk.swap(true, Ordering::AcqRel)
                                && matches!(
                                    new_status,
                                    RemoteStatus::Connected | RemoteStatus::Local
                                )
                            {
                                session_for_refresh.refresh_history();
                            }
                        }
                    }
                });
                dirty_wk.store(true, Ordering::Release);
                // Repaint now instead of waiting for the frame pump's next
                // tick: this is the path every PTY/SSH byte takes, so the
                // pump can stay slow while idle without adding latency to
                // terminal output.
                let _ = status_entity.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();

        // Spawn the fade-out watcher for both remote and local terminals.
        // For remote (SSH / Telnet) sessions it hides the overlay after the
        // connection establishes. For local terminals it hides the overlay
        // once `PendingPtyBackend` finishes constructing the real `PtyBackend`
        // and `update_status(Local, ...)` flips `fade_out_started`.
        {
            let overlay_fade = overlay.clone();
            let dirty_fade = needs_repaint.clone();
            let fade_entity = cx.entity().downgrade();
            // Event-driven rather than polled: every status change already
            // broadcasts a session wakeup, so this parks on that channel
            // instead of re-checking the flag every 50 ms. A connection that
            // never fades out (a failed attempt, a session that stays
            // connecting) therefore costs nothing at all, where the old loop
            // kept waking every terminal tab forever.
            let mut fade_rx = session_wakeup;
            cx.spawn(async move |_this, cx| {
                loop {
                    let (is_connected, is_local, already_fading, is_hidden) = {
                        let ov = overlay_fade.lock();
                        (
                            ov.status == RemoteStatus::Connected,
                            ov.status == RemoteStatus::Local,
                            ov.fade_out_started,
                            ov.hidden,
                        )
                    };
                    if is_hidden {
                        return;
                    }
                    if is_connected || is_local || already_fading {
                        // Remote sessions dwell briefly on "✓ Connected" so the
                        // user sees the confirmation before the 360ms dissolve
                        // and right-panel glide-in start together in lockstep.
                        // Local terminals fade out right away.
                        if is_connected && !already_fading {
                            smol::Timer::after(std::time::Duration::from_millis(180)).await;
                            let mut ov = overlay_fade.lock();
                            if ov.status != RemoteStatus::Connected || ov.hidden {
                                continue;
                            }
                            ov.fade_out_started = true;
                            drop(ov);
                            dirty_fade.store(true, Ordering::Release);
                            let _ = fade_entity.update(cx, |_, cx| cx.notify());
                        }
                        smol::Timer::after(std::time::Duration::from_millis(380)).await;
                        let mut ov = overlay_fade.lock();
                        if !ov.fade_out_started {
                            continue;
                        }
                        ov.mark_hidden();
                        drop(ov);
                        dirty_fade.store(true, Ordering::Release);
                        let _ = fade_entity.update(cx, |_, cx| cx.notify());
                        return;
                    }
                    if fade_rx.recv().await.is_err() {
                        // Backend gone; nothing left to fade.
                        return;
                    }
                }
            })
            .detach();
        }
    }

    /// Spawn the ~120 Hz frame pump: notifies the entity at most ~120
    /// times a second and only when the dirty flag is set, advances the
    /// connecting spinner's rotation, and keeps repainting while overlay
    /// log rows are mid-fade-in. Constructor-only — see
    /// [`Self::spawn_backend_listeners`] for why `reconnect` must not
    /// spawn another pump. The loop exits when the entity is dropped.
    fn spawn_frame_pump(
        overlay: &SharedOverlayState,
        needs_repaint: &Arc<AtomicBool>,
        in_background: &Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        // Frame pump: at most ~120Hz, notify only when dirty.
        let dirty_pump = needs_repaint.clone();
        let bg_pump = in_background.clone();
        let overlay_dirty_pump = overlay.clone();
        let pump_entity = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            // One full revolution per ~1.4s feels calm and unhurried on the
            // SSH connecting screen. At 120Hz that's ~2π/168 rad per tick,
            // encoded as milliradians to keep the atomic integer-friendly.
            const TWO_PI_MRAD: u32 = (std::f32::consts::TAU * 1000.0) as u32;
            const TICKS_PER_REV: u32 = 168;
            const STEP_MRAD: u32 = TWO_PI_MRAD / TICKS_PER_REV;
            // Log row fade-in duration. Must match `LOG_ROW_FADE_IN` in
            // `connection_overlay::render_connection_overlay` (with a little
            // slack) so the repaint loop keeps ticking for the full transition.
            const LOG_FADE_MS: u128 = 460;
            // The 120 Hz cadence exists for animations (the spinner, log
            // fades). Once nothing is animating the pump drops to a slow tick:
            // it no longer needs to catch anything quickly, because every
            // path that dirties the view calls `cx.notify()` itself (terminal
            // data through the wakeup listener below, input handlers on the
            // spot). Polling at full speed while idle cost every open tab 120
            // task wakeups and overlay locks per second, forever.
            const ANIM_TICK: std::time::Duration = std::time::Duration::from_micros(8333);
            const IDLE_TICK: std::time::Duration = std::time::Duration::from_millis(50);
            const BACKGROUND_TICK: std::time::Duration = std::time::Duration::from_millis(500);
            let mut fast_tick = true;
            loop {
                let is_bg = bg_pump.load(Ordering::Relaxed);
                let tick = if is_bg {
                    BACKGROUND_TICK
                } else if fast_tick {
                    ANIM_TICK
                } else {
                    IDLE_TICK
                };
                smol::Timer::after(tick).await;
                if bg_pump.load(Ordering::Relaxed) {
                    if pump_entity.upgrade().is_none() {
                        break;
                    }
                    continue;
                }
                let ov = overlay_dirty_pump.lock();
                // Fold the overlay-side dirty flag (set from non-gpui threads,
                // e.g. the SSH backend pushing a host-key prompt) into the
                // view's own needs_repaint flag.
                if ov.dirty.swap(false, Ordering::AcqRel) {
                    dirty_pump.store(true, Ordering::Release);
                }
                // While the connecting spinner is on screen, advance its
                // rotation and keep the view dirty so it repaints every
                // tick for a smooth spin.
                let spin = !ov.hidden
                    && ov.status == RemoteStatus::Connecting
                    && ov.pending_host_key.is_none();
                // Also keep repainting while any log row is still
                // mid-fade-in, so each entry's gpui-animation transition
                // actually plays out (without this, only the last row of a
                // batch gets visible animation because earlier rows' redraws
                // stop before their transition finishes).
                let now = std::time::Instant::now();
                let logs_animating = ov
                    .logs
                    .iter()
                    .any(|e| now.duration_since(e.added_at).as_millis() < LOG_FADE_MS);
                let fading_out = ov.is_fading_out();
                let spinner_rotation = ov.spinner_rotation.clone();
                drop(ov);
                if spin {
                    let prev = spinner_rotation.load(Ordering::Relaxed);
                    let next = prev.wrapping_add(STEP_MRAD) % TWO_PI_MRAD;
                    spinner_rotation.store(next, Ordering::Relaxed);
                    dirty_pump.store(true, Ordering::Release);
                }
                if logs_animating || fading_out {
                    dirty_pump.store(true, Ordering::Release);
                }
                fast_tick = spin || logs_animating || fading_out;
                if dirty_pump.swap(false, Ordering::AcqRel) {
                    if pump_entity.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }
        })
        .detach();
    }

    pub fn monitor(&self) -> Option<&dyn CrabPortMonitor> {
        self.session.monitor()
    }

    /// Returns `true` once the connection overlay has either begun fading out
    /// or is already hidden. Used by `layouts::content` to synchronize the
    /// right-hand panel's glide-in with the overlay dissolve so the centered
    /// "Connected" screen doesn't jump sideways while still opaque.
    pub fn is_overlay_fading_or_hidden(&self) -> bool {
        let ov = self.overlay.lock();
        ov.fade_out_started || ov.hidden
    }

    pub fn allow_sftp(&self) -> bool {
        self.session.allow_sftp()
    }

    /// Release all UI-only caches and window-bound subscriptions before the
    /// macOS main window closes to the Dock, while keeping the live PTY/SSH
    /// session intact.
    pub fn prepare_for_background(&mut self, cx: &mut App) {
        self.in_background.store(true, Ordering::Release);
        self.is_focused.store(false, Ordering::Relaxed);
        self.focus_sub = None;
        self.applied_font_signature = None;
        self.render_cache.lock().clear_all();
        self.last_bounds.lock().take();
        self.selection.lock().take();
        self.marked_text.lock().take();
        self.search_state = None;
        self.search_visible = false;
        self.search_matches.clear();
        self.search_matches.shrink_to_fit();
        self.search_active = None;
        self.blocks_search_block_id = None;
        self.blocks_search_matches.clear();
        self.blocks_search_active = None;
        self.blocks_search_filter = false;
        // Release window-bound follow-up composers inside any inline `/agent`
        // blocks while preserving their conversation history & live streams.
        for agent in self.blocks.agent_blocks.values() {
            agent.update(cx, |a, _| a.prepare_for_background());
        }
        // Drop window-bound Blocks composer state & old-window TooltipController
        // so reopening the macOS window constructs fresh subscriptions bound to
        // the new window instead of keeping stale entities tied to the closed one.
        self.blocks.input_state = None;
        self.blocks.model_combo_search = None;
        self.blocks.model_combo_open = false;
        self.blocks.context_picker_open = false;
        self.blocks.output_selection = None;
        self.blocks.hovered_link = None;
        self.blocks.comp_menu_was_open = false;
        self.blocks_ui_was_active = false;
        self.tooltip = None;
    }

    /// Resume UI rendering after a fresh macOS window re-attaches this live
    /// terminal view.
    pub fn resume_from_background(&mut self) {
        self.in_background.store(false, Ordering::Release);
        // If the session was already connected (or local) before or while
        // parked in background, ensure the connection overlay is marked hidden
        // so `is_overlay_fading_or_hidden()` never blocks the right-hand panel.
        {
            let mut ov = self.overlay.lock();
            if matches!(ov.status, RemoteStatus::Connected | RemoteStatus::Local) && !ov.hidden {
                ov.mark_hidden();
            }
        }
        self.needs_repaint.store(true, Ordering::Release);
    }

    /// Notify `CrabportApp` that this pane gained focus (used by Blocks mode
    /// interactions such as clicking full-pane block output or focusing the
    /// Blocks composer, whose `TextareaState` has its own `FocusHandle`
    /// distinct from `TerminalView::focus_handle`).
    pub(crate) fn notify_pane_focused(&self, cx: &mut Context<Self>) {
        if let Some(cb) = &self.on_focused {
            let cb = cb.clone();
            let pane_id = self.count;
            cx.defer(move |cx| cb(pane_id, cx));
        }
    }

    pub fn allow_history(&self) -> bool {
        self.session.allow_history()
    }

    pub fn allow_snippets(&self) -> bool {
        self.session.allow_snippets()
    }

    pub fn allow_tunnels(&self) -> bool {
        self.session.allow_tunnels()
    }

    /// The persisted host id this terminal is connected to, or `None` for
    /// local PTY tabs. Used by the Tunnels panel to filter the tunnel list
    /// to only those belonging to this terminal's host.
    pub fn host_id(&self) -> Option<i64> {
        self.host_id
    }

    pub fn sftp_entries(&self) -> Option<std::sync::Arc<Vec<crabport_sftp::FileEntry>>> {
        self.session.sftp_entries()
    }

    pub fn sftp_cwd(&self) -> Option<std::sync::Arc<String>> {
        self.session.sftp_cwd()
    }

    pub fn sftp_navigate(&self, path: &str) {
        self.session.sftp_navigate(path)
    }

    pub fn sftp_download(&self, remote_path: &str, local_path: &str) {
        self.session.sftp_download(remote_path, local_path);
    }

    pub fn sftp_upload(&self, local_path: &str, remote_path: &str) {
        self.session.sftp_upload(local_path, remote_path);
    }

    /// Upload multiple files in a single batch transfer. Falls back to
    /// per-file upload if the remote doesn't support tar. Completion is
    /// reported via the backend's event stream.
    pub fn sftp_upload_batch(&self, items: &[(String, String)]) {
        self.backend.sftp_upload_batch(items);
    }

    /// Controlled variants: the transfer observes `control`, so the transfer
    /// panel can pause / resume / cancel it and read live byte progress.
    ///
    /// See [`crabport_sftp::TransferControl`] and
    /// [`crabport_terminal::terminal::CrabPortTerminal::sftp_download_controlled`].
    pub fn sftp_download_controlled(
        &self,
        remote_path: &str,
        local_path: &str,
        control: std::sync::Arc<crabport_sftp::TransferControl>,
    ) {
        self.session
            .sftp_download_controlled(remote_path, local_path, control);
    }

    /// See [`Self::sftp_download_controlled`].
    pub fn sftp_upload_controlled(
        &self,
        local_path: &str,
        remote_path: &str,
        control: std::sync::Arc<crabport_sftp::TransferControl>,
    ) {
        self.session
            .sftp_upload_controlled(local_path, remote_path, control);
    }

    /// See [`Self::sftp_download_controlled`].
    pub fn sftp_upload_batch_controlled(
        &self,
        items: &[(String, String)],
        control: std::sync::Arc<crabport_sftp::TransferControl>,
    ) {
        self.session.sftp_upload_batch_controlled(items, control);
    }

    /// Snapshot of this session's command history, most-recent-first.
    /// Returns an empty vec for local terminals or sessions without a
    /// backend that tracks history.
    pub fn command_history(&self) -> Vec<String> {
        self.session.command_history()
    }

    /// Trigger a fresh read of the shell's TTY history file. The backend
    /// broadcasts a `BackendEvent::HistoryLoaded` once the data is ready,
    /// which the session forwards into `command_history` (and the next
    /// render picks up via [`Self::command_history`]).
    pub fn refresh_history(&self) {
        self.session.refresh_history();
    }

    /// Cloned handle to the shared command-history buffer. Used when
    /// splitting this pane so the new pane shares the same history.
    pub fn command_history_arc(
        &self,
    ) -> Arc<parking_lot::Mutex<std::collections::VecDeque<String>>> {
        self.session.command_history_arc()
    }

    /// Write raw bytes to the terminal **without** capturing them as a
    /// command. Used by the History panel's "paste" action so inserting a
    /// historical command into the input line doesn't re-record it.
    pub fn write_raw(&self, data: &[u8]) {
        self.session.write_raw(data);
    }

    /// Plain-text dump of the session's last `max_lines` lines (scrollback +
    /// visible screen). Used by the AI agent's `terminal_read` tool.
    pub fn dump_text(&self, max_lines: usize) -> String {
        self.session.dump_text(max_lines)
    }

    /// Like [`Self::dump_text`], but never blocks: `None` when the reader
    /// thread holds the terminal lock, so the caller can retry on its next
    /// tick instead of stalling whatever it is doing (the agent's command
    /// output wait polls this while the UI keeps painting).
    pub fn try_dump_text(&self, max_lines: usize) -> Option<String> {
        self.session.try_dump_text(max_lines)
    }

    /// Subscribe to the backend's event stream — the AI panel's SFTP tools
    /// await transfer-completion events on it (alongside this view's own
    /// listener and the session's parser loop; everyone gets every event).
    pub fn subscribe_backend(
        &self,
    ) -> async_broadcast::Receiver<crabport_terminal::terminal::BackendEvent> {
        self.session.subscribe_backend()
    }

    /// Whether this session's backend can run commands out of band — the AI
    /// agent's implicit execution mode (`terminal_exec`). False for
    /// connection types whose only stream is the interactive session
    /// (Telnet, Serial), and on platforms without a local captured-exec
    /// implementation.
    pub fn allow_exec_capture(&self) -> bool {
        self.session.allow_exec_capture()
    }

    /// Run `command` out of band and capture its output — an extra
    /// channel/process on the same connection, never a write to the shell.
    /// The receiver yields exactly once: the command's combined output and
    /// exit status, or the output so far when `timeout` elapses or `cancel`
    /// is flipped (the tool card's stop button).
    pub fn exec_capture(
        &self,
        command: &str,
        timeout: std::time::Duration,
        cancel: crabport_terminal::terminal::ExecCancel,
    ) -> async_channel::Receiver<crabport_terminal::terminal::ExecOutput> {
        self.session.exec_capture(command, timeout, cancel)
    }

    /// The font family terminals render with, per the user's settings. Exposed
    /// so other surfaces can present shell text in the same face — the AI
    /// panel's tool cards show a command exactly as the terminal will.
    pub fn mono_font_family() -> String {
        fonts::font_family()
    }

    /// Directory the shell last reported (OSC 7), if shell integration is
    /// active. Tool cards show it so the user knows where a command runs.
    pub fn cwd(&self) -> Option<&str> {
        self.last_cwd.as_deref()
    }

    /// Foreground process name last reported by shell integration.
    pub fn foreground_process(&self) -> Option<&str> {
        self.last_process.as_deref()
    }

    /// Copy the current selection (or the whole visible grid if no
    /// selection) to the clipboard. Equivalent to the `TerminalAction::Copy`
    /// keyboard shortcut — sets the `pending_copy` flag, which the next
    /// render tick consumes. Used by the terminal right-click context menu.
    pub fn trigger_copy(&mut self, cx: &mut Context<Self>) {
        self.pending_copy = true;
        cx.notify();
    }

    /// Paste the current clipboard contents into the terminal. Equivalent
    /// to the `TerminalAction::Paste` keyboard shortcut — sets the
    /// `pending_paste` flag, which the next render tick consumes. Used by
    /// the terminal right-click context menu.
    pub fn trigger_paste(&mut self, cx: &mut Context<Self>) {
        self.pending_paste = true;
        cx.notify();
    }

    /// Whether the terminal currently has a non-empty text selection.
    /// Used by the right-click context menu to decide whether to enable
    /// the "Copy" item.
    pub fn has_selection(&self) -> bool {
        if self.blocks.has_output_selection() {
            return true;
        }
        self.selection
            .lock()
            .as_ref()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }

    /// Clear the current text selection. Used by the right-click context
    /// menu's "Clear Selection" item.
    pub fn clear_selection(&mut self) {
        *self.selection.lock() = None;
        self.blocks.clear_output_selection();
    }

    /// Clear the terminal screen by asking the shell to run `clear`.
    //
    // We send the `clear` command through the PTY (via `write_raw`, which
    // doesn't record it into the command history) rather than feeding
    // ANSI escape sequences directly into the term grid via `feed_escape`.
    // The reason: `feed_escape(b"\x1b[2J\x1b[H")` erases the visible grid
    // but the shell has no idea the screen was cleared, so it won't
    // redraw its prompt — the `[user@host] ...` prompt vanishes and the
    // user is left with a blank screen until they press Enter.
    //
    // By running `clear` as a shell command, the shell's own `clear`
    // implementation sends the right escape sequences AND redraws the
    // prompt via its precmd/preprompt hook, so the result matches what
    // the user expects from typing `clear` at the prompt.
    //
    // `write_raw` is used instead of `write` so the `clear` invocation
    // isn't captured into the command history (it's a UI action, not a
    // user command).
    pub fn clear_screen(&mut self) {
        self.session.write_raw(b"clear\n");
        self.session.scroll_to_bottom();
    }

    /// Reset the terminal by running `reset` in the shell. This performs
    // a full terminal reset (re-initializes the terminal state, clears
    // scrollback, redraws the prompt) — heavier than `clear_screen`.
    //
    // Like [`clear_screen`], we send `reset\n` through the PTY via
    // `write_raw` rather than feeding `ESC c` (RIS) directly into the
    // term grid. `ESC c` resets the terminal emulator's state but the
    // shell doesn't know it happened, so the prompt wouldn't redraw.
    // Running `reset` as a command lets the shell + `reset` binary
    // coordinate the full reset sequence and prompt redraw.
    //
    // Note: `reset` may not exist on all systems (e.g. minimal
    // embedded shells). On systems without it, the shell will print
    // "command not found" — a tolerable failure mode. If this becomes
    // a real issue we can fall back to `stty sane` + `clear`.
    pub fn reset_terminal(&mut self) {
        self.session.write_raw(b"reset\n");
        self.session.scroll_to_bottom();
    }

    /// Delete a remote file or directory. The backend stats the path to
    /// decide between `remove_file` and recursive `remove_dir`.
    pub fn sftp_delete(&self, remote_path: &str) {
        self.session.sftp_delete(remote_path);
    }

    /// Create a directory on the remote host (non-recursive). Completion is
    /// reported through the backend's event stream; on success the SFTP
    /// listing is auto-refreshed by the terminal's `SftpTransferFinished`
    /// handler.
    pub fn sftp_mkdir(&self, remote_path: &str) {
        self.backend.sftp_mkdir(remote_path);
    }

    /// Rename a remote file or directory. Forwards directly to the backend
    /// (`TerminalSession` doesn't expose a wrapper yet) via the cloned
    /// `backend` `Arc`. Completion is reported through the backend's event
    /// stream as `BackendEvent::SftpTransferFinished`.
    pub fn sftp_rename(&self, old_path: &str, new_path: &str) {
        self.backend.sftp_rename(old_path, new_path);
    }

    /// Download a remote file to a local temp path and open it in the OS
    /// default editor. Forwards directly to the backend. Completion is
    /// reported through the backend's event stream.
    pub fn sftp_open_in_editor(&self, remote_path: &str) {
        self.backend.sftp_open_in_editor(remote_path);
    }

    /// Latest SFTP transfer progress, or `None` if no transfer is in flight.
    /// Read by the terminal toolbar to render a stage-aware progress log.
    pub fn sftp_progress(&self) -> Option<&SftpProgress> {
        self.sftp_progress.as_ref()
    }

    pub fn set_on_backend_closed(&mut self, f: impl Fn(&mut App) + 'static) {
        self.on_backend_closed = Some(Rc::new(f));
    }

    /// See [`Self::on_connection_result`]. `success` + optional error text.
    pub fn set_on_connection_result(
        &mut self,
        f: impl Fn(bool, Option<String>, &mut App) + 'static,
    ) {
        self.on_connection_result = Some(Rc::new(f));
    }

    /// Fire `on_connection_result` for the current attempt if it hasn't
    /// fired yet. `recorded` is the per-attempt once-flag shared by the
    /// backend-event and wakeup listeners of that attempt.
    fn fire_connection_result(
        &self,
        recorded: &Arc<AtomicBool>,
        success: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if recorded.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(cb) = self.on_connection_result.clone() {
            cx.defer(move |cx| cb(success, error, cx));
        }
    }

    /// The stable pane id this view was created with (passed as `count` to
    /// the constructor). The app uses it to identify which pane in a split
    /// tree received keyboard focus, so `split_active_pane` operates on the
    /// focused pane rather than just the last-clicked one.
    pub fn pane_id(&self) -> u64 {
        self.count
    }

    /// Whether this pane currently has keyboard focus. Read by the app to
    /// determine which pane to split (the focused one) without relying on
    /// mouse-click bookkeeping.
    pub fn is_focused(&self) -> bool {
        self.is_focused.load(Ordering::Acquire)
    }

    /// Set the callback invoked whenever `sftp_progress` changes. The app
    /// uses this to trigger a re-render of the toolbar (which reads the
    /// progress snapshot) without observing every terminal repaint.
    pub fn set_on_sftp_progress_changed(&mut self, f: impl Fn(&mut App) + 'static) {
        self.on_sftp_progress_changed = Some(Rc::new(f));
    }

    /// Sets the callback invoked when an SFTP transfer finishes. The app uses
    /// this to show a success/failure toast notification.
    pub fn set_on_sftp_transfer_finished(
        &mut self,
        f: impl Fn(SftpTransferKind, bool, String, &mut App) + 'static,
    ) {
        self.on_sftp_transfer_finished = Some(Rc::new(f));
    }

    /// Sets the callback invoked when the foreground process changes (new
    /// cwd or new process name). The callback receives this pane's tab id
    /// (`count`), the new cwd, and the process name (e.g. `zsh`, `cargo`).
    pub fn set_on_cwd_changed(
        &mut self,
        f: impl Fn(u64, std::path::PathBuf, String, &mut App) + 'static,
    ) {
        self.on_cwd_changed = Some(Rc::new(f));
    }

    /// Set the callback invoked when this pane receives keyboard focus. The
    /// app uses it to mark this pane as the active pane of its tab, so that
    /// `split_active_pane` and the toolbar follow keyboard focus (not just
    /// mouse clicks). The callback receives this pane's id.
    pub fn set_on_focused(&mut self, f: impl Fn(u64, &mut App) + 'static) {
        self.on_focused = Some(Rc::new(f));
    }

    /// Set the callback invoked when the user triggers a split via keyboard
    /// shortcut. The app calls `split_active_pane` with the given direction.
    pub fn set_on_split_request(
        &mut self,
        f: impl Fn(crate::views::terminal::split::SplitDir, &mut App) + 'static,
    ) {
        self.on_split_request = Some(Rc::new(f));
    }

    /// Clone of the current `on_split_request` callback, if any. Exposed so
    /// the right-click context menu can invoke the same split path as the
    /// keyboard shortcut without the app having to re-resolve the target
    /// pane.
    pub fn on_split_request_cb(
        &self,
    ) -> Option<Rc<dyn Fn(crate::views::terminal::split::SplitDir, &mut App)>> {
        self.on_split_request.clone()
    }

    /// Set the callback invoked when the user asks to close this pane
    /// (⌘W). The app collapses the split the pane belongs to, or closes
    /// the whole tab when this was the last pane.
    pub fn set_on_close_request(&mut self, f: impl Fn(&mut App) + 'static) {
        self.on_close_request = Some(Rc::new(f));
    }

    /// Set the callback invoked when the user types or pastes into this pane.
    /// Used for tab-scoped sync input broadcast across split panes.
    pub fn set_on_user_input(&mut self, f: impl Fn(&[u8], &mut App) + 'static) {
        self.on_user_input = Some(Rc::new(f));
    }

    /// Write bytes received from a sibling pane's sync-input broadcast.
    /// Deliberately does NOT fire `on_user_input` so broadcasts cannot loop.
    pub fn set_on_blocks_sync(
        &mut self,
        f: impl Fn(blocks::BlockSyncMsg, &mut Window, &mut App) + 'static,
    ) {
        self.on_blocks_sync = Some(Rc::new(f));
    }

    /// Register a handler for Blocks mode slash commands (e.g. `/agent <prompt>`).
    pub fn set_on_blocks_slash_command(
        &mut self,
        f: impl Fn(u64, blocks::BlockSlashCommand, &mut Window, &mut App) -> bool + 'static,
    ) {
        self.on_blocks_slash_command = Some(Rc::new(f));
    }

    /// Install the factory that produces an [`AiSession`] bound to this pane's
    /// current tab for inline Blocks `/agent` sessions.
    pub fn set_ai_session_factory(
        &mut self,
        f: impl Fn(&mut App) -> Option<crate::views::panel::ai::AiSession> + 'static,
    ) {
        self.ai_session_factory = Some(Rc::new(f));
    }

    /// True if this pane currently holds at least one inline `/agent` block.
    pub fn has_block_agents(&self) -> bool {
        !self.blocks.agent_blocks.is_empty()
    }

    /// Rebind every parked inline `/agent` block onto a fresh `AiSession` after
    /// restoring from macOS background parking.
    pub fn rebind_block_agents(
        &mut self,
        session: crate::views::panel::ai::AiSession,
        cx: &mut Context<Self>,
    ) {
        let agents: Vec<Entity<block_agent::BlockAgentView>> =
            self.blocks.agent_blocks.values().cloned().collect();
        for agent in agents {
            let s = session.clone();
            agent.update(cx, |a, _| a.rebind_session(s));
        }
    }

    pub fn write_synced_bytes(&mut self, data: &[u8], cx: &mut Context<Self>) {
        if data.is_empty() {
            return;
        }
        // When this sibling pane is in Blocks Block Mode (and not inside a
        // full-screen TUI like Vim), materialize newline-terminated broadcast
        // commands as real Blocks Command Blocks instead of silently writing to
        // the hidden PTY.
        let blocks_active = crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
            && !self.session.alt_screen_active();
        if blocks_active {
            if data == [0x03] {
                self.session.write_raw(data);
                self.needs_repaint.store(true, Ordering::Release);
                cx.notify();
                return;
            }
            if (data.ends_with(b"\r") || data.ends_with(b"\n"))
                && let Ok(text) = std::str::from_utf8(data)
            {
                let cmd = text.trim_end_matches(['\r', '\n']);
                if !cmd.trim().is_empty() {
                    let cwd_hint = self.resolved_blocks_cwd();
                    let prefs = self.blocks_engine_prefs();
                    let _ = self
                        .blocks
                        .submit_command(cmd, cwd_hint.as_deref(), &self.session, prefs);
                    self.blocks_bridge
                        .sync_snapshot(self.blocks.blocks(), self.blocks.selected_block());
                    self.needs_repaint.store(true, Ordering::Release);
                    cx.notify();
                    return;
                }
            }
        }
        self.session.write(data);
        self.session.scroll_to_bottom();
        cx.notify();
    }

    /// Apply a mirrored Blocks draft or clear event broadcast from a sibling
    /// pane while Sync Input is enabled.
    pub fn apply_synced_blocks_msg(
        &mut self,
        msg: &blocks::BlockSyncMsg,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
            || self.session.alt_screen_active()
        {
            return;
        }
        match msg {
            blocks::BlockSyncMsg::Draft(text) => {
                if let Some(input_state) = self.blocks.input_state.clone() {
                    if input_state.read(cx).value().as_str() != text.as_str() {
                        self.syncing_blocks_draft = true;
                        let end = text.len();
                        input_state.update(cx, |state, cx| {
                            state.set_value(text.clone(), window, cx);
                            state.set_selected_range(end..end, cx);
                        });
                        self.syncing_blocks_draft = false;
                        cx.notify();
                    }
                }
            }
            blocks::BlockSyncMsg::Clear => {
                self.blocks.clear_blocks(cx);
                self.blocks_bridge
                    .sync_snapshot(self.blocks.blocks(), self.blocks.selected_block());
                cx.notify();
            }
        }
    }

    /// Write user-originated input bytes to the PTY and notify the sync-input
    /// broadcast hook (if wired).
    fn write_user_bytes(&self, data: &[u8], cx: &mut App) {
        self.session.write(data);
        if let Some(cb) = self.on_user_input.clone() {
            cb(data, cx);
        }
    }

    /// Set the callback invoked when the user right-clicks inside this
    /// terminal pane. The app uses it to show a context menu with
    /// Copy/Paste/Select-All actions scoped to this pane. The callback
    /// receives this pane's id and the click position (window-relative
    /// pixels).
    pub fn set_on_context_menu(
        &mut self,
        f: impl Fn(u64, gpui::Point<gpui::Pixels>, &mut App) + 'static,
    ) {
        self.on_context_menu = Some(Rc::new(f));
    }

    /// Attach a `CrabPortTunnel` view of this tab's backend, so the Tunnels
    /// panel can start "borrowed" tunnels reusing this SSH connection.
    /// Only set for SSH tabs (local PTY backends have no tunnel source).
    pub fn set_tunnel_source(&mut self, source: Arc<dyn CrabPortTunnel>) {
        self.tunnel_source = Some(source);
    }

    /// The tunnel source backing this tab, if it's an SSH session. Used by
    /// the Tunnels panel to start borrowed tunnels.
    pub fn tunnel_source(&self) -> Option<&Arc<dyn CrabPortTunnel>> {
        self.tunnel_source.as_ref()
    }

    // --- Split-pane support ---
    //
    // A split pane gets its own *independent* PTY/channel on the same
    // underlying connection (SSH: new session channel + PTY + shell on the
    // existing authenticated handle; local: new shell process; Telnet: new
    // connection since Telnet has no channel multiplexing). Each pane has
    // its own term grid, scrollback, and input/output — they are fully
    // independent, not mirrored.

    /// The remote host label (empty for local PTY).
    pub fn remote_host(&self) -> &str {
        &self.remote_host
    }

    /// SSH connection info, if this is an SSH tab.
    pub fn ssh_info(&self) -> Option<&SshConnectionInfo> {
        self.ssh_info.as_ref()
    }

    /// Telnet connection info, if this is a Telnet tab.
    pub fn telnet_info(&self) -> Option<&TelnetConnectionInfo> {
        self.telnet_info.as_ref()
    }

    /// Serial connection info, if this is a Serial tab.
    pub fn serial_info(&self) -> Option<&SerialConnectionInfo> {
        self.serial_info.as_ref()
    }

    /// The shared connection-overlay state (host-key prompt, etc.).
    pub fn overlay_state(&self) -> SharedOverlayState {
        self.overlay.clone()
    }

    /// The tunnel source Arc, if any (for SSH tabs).
    pub fn tunnel_source_arc(&self) -> Option<Arc<dyn CrabPortTunnel>> {
        self.tunnel_source.clone()
    }

    /// Canonical OS / Linux distribution slug detected for this terminal
    /// session (`"ubuntu"`, `"debian"`, `"macos"`, `"windows"`, `"openwrt"`, …).
    /// Prefers the live monitor's detected value and falls back to the cached
    /// DB value seeded at tab creation so the icon renders immediately while
    /// connecting.
    pub fn detected_os_id(&self) -> Option<Arc<str>> {
        self.session
            .monitor()
            .and_then(|m| m.metrics().os_id)
            .or_else(|| self.cached_os_id.clone())
    }

    pub fn set_cached_os_id(&mut self, os_id: Option<String>) {
        self.cached_os_id = os_id
            .filter(|s| !s.trim().is_empty())
            .map(Arc::<str>::from);
    }

    pub fn set_on_os_detected(&mut self, cb: impl Fn(i64, String, &mut App) + 'static) {
        self.on_os_detected = Some(Rc::new(cb));
    }

    /// Cx-free handles into this session, snapshotted for work that must run
    /// off the UI thread (the AI agent's tools — see
    /// [`crate::views::panel::ai`]).
    pub fn agent_handles(&self) -> AgentTerminalHandles {
        AgentTerminalHandles {
            session: self.session.clone(),
            backend: self.backend.clone(),
            tunnel_source: self.tunnel_source.clone(),
            host_id: self.host_id,
            pane_id: self.count,
            cwd: self.resolved_blocks_cwd(),
            blocks_bridge: self.blocks_bridge.clone(),
            needs_repaint: self.needs_repaint.clone(),
        }
    }

    /// Set the tunnel source (optional builder, used by split-pane creation
    /// to share the SSH tunnel source with the new pane).
    pub fn with_tunnel_source_opt(mut self, source: Option<Arc<dyn CrabPortTunnel>>) -> Self {
        self.tunnel_source = source;
        self
    }

    /// Create a new [`TerminalView`] for a split pane. The new pane gets an
    /// independent PTY/channel via `backend.spawn_channel()`:
    /// - **SSH**: opens a new session channel on the existing authenticated
    ///   connection (no re-auth, no new TCP connect).
    /// - **Local PTY**: spawns a new shell process.
    /// - **Telnet**: `spawn_channel` returns `None`, so the caller falls
    ///   back to creating a new `TelnetBackend` (new TCP connection).
    ///
    /// Returns `None` if the backend can't spawn a channel.
    pub fn spawn_channel_backend(
        &self,
        _cols: u16,
        _rows: u16,
    ) -> Option<Arc<dyn crabport_terminal::terminal::CrabPortTerminal>> {
        self.backend.spawn_channel(80, 24)
    }

    /// Returns the host-key info for a currently-pending host-key prompt,
    /// if any. The prompt stays pending in the overlay until resolved via
    /// [`resolve_pending_host_key`]. Used by the global alert controller
    /// flow: `render_content` reads this to decide whether to show the
    /// alert, and the alert's confirm/cancel callbacks call
    /// [`resolve_pending_host_key`] to unblock the SSH backend.
    pub fn pending_host_key_info(&self) -> Option<HostKeyInfo> {
        self.overlay
            .lock()
            .pending_host_key
            .as_ref()
            .map(|p| p.info.clone())
    }

    /// Resolve a pending host-key prompt: `accept = true` continues the
    /// connection, `false` aborts it. No-op if no prompt is pending.
    pub fn resolve_pending_host_key(&self, accept: bool) {
        let mut ov = self.overlay.lock();
        if let Some(mut p) = ov.pending_host_key.take() {
            p.resolve(accept);
            if accept {
                ov.log(ConnectionLogLevel::Info, "Host key accepted — continuing…");
            } else {
                ov.log(
                    ConnectionLogLevel::Error,
                    "Host key rejected — connection aborted",
                );
            }
        }
    }

    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        // Reset cached remote `$PATH` command list so the reconnected host is
        // probed fresh.
        self.blocks.remote_available_commands = None;
        self.blocks.remote_commands_probe_started = false;
        // Try SSH first, then Telnet, then Serial.
        let backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal> =
            if let Some(info) = self.ssh_info.clone() {
                let verifier = crate::views::terminal::connection_overlay::make_host_key_verifier(
                    self.overlay.clone(),
                );
                let overlay_cb = self.overlay.clone();
                Arc::new(crabport_ssh::backend::SshBackend::new(
                    info,
                    80,
                    24,
                    Arc::new(move |msg: String| {
                        overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
                    }),
                    Some(verifier),
                ))
            } else if let Some(info) = self.telnet_info.clone() {
                let overlay_cb = self.overlay.clone();
                Arc::new(TelnetBackend::new(
                    info,
                    80,
                    24,
                    Arc::new(move |msg: String| {
                        overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
                    }),
                ))
            } else if let Some(info) = self.serial_info.clone() {
                let overlay_cb = self.overlay.clone();
                Arc::new(SerialBackend::new(
                    info,
                    Arc::new(move |msg: String| {
                        overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
                    }),
                ))
            } else {
                return;
            };

        self.session.close();

        gpui_animation::reset_transition(&ElementId::Name(
            format!("connection-overlay-{}", self.count).into(),
        ));

        {
            let mut ov = self.overlay.lock();
            ov.update_status(RemoteStatus::Connecting, &self.remote_host);
        }

        let cols: usize = 80;
        let rows: usize = 24;

        // Carry the command-history buffer over to the fresh session. Split
        // panes share this `Arc` with their siblings, so the sharing must
        // survive a reconnect; a standalone pane simply keeps the history it
        // had before the drop.
        let history = self.session.command_history_arc();
        let session = Arc::new(TerminalSession::new_with_shared_history(
            backend.clone(),
            cols,
            rows,
            history,
        ));
        session.start();

        // Kitty keyboard protocol is negotiated on demand by `TerminalSession`
        // when the program requests it (see note in `new_with_cwd`).

        // Re-install command-history persistence: the callback lives on the
        // session, so without this the fresh session would capture commands
        // in memory but never write them to the Store again. The capture
        // path is the Enter-byte-triggered grid read-back (see
        // `with_backend_and_host_and_overlay_and_history`), which is
        // password-safe.
        if let Some(hid) = self.host_id {
            let store_for_cb = crate::app_state::AppState::store(cx);
            session.set_on_command(Some(std::sync::Arc::new(move |cmd: &str| {
                let _ = store_for_cb.lock().add_command(hid, cmd);
            })));
        }

        self.render_cache.lock().clear_all();

        // Fresh per-attempt listeners for the new session (fresh
        // `conn_recorded` once-flag included). The ~120 Hz frame pump
        // spawned by the constructor keeps polling the same shared
        // `overlay` / `needs_repaint` handles across reconnects, so it is
        // deliberately NOT re-spawned here — re-spawning would leak one
        // timer task per reconnect.
        let overlay = self.overlay.clone();
        let needs_repaint = self.needs_repaint.clone();
        Self::spawn_backend_listeners(&session, &overlay, &needs_repaint, cx);

        self.session = session;
        self.backend = backend;
        self.blocks.clear_blocks(cx);
        cx.notify();
    }

    // -----------------------------------------------------------------
    // Blocks Mode command execution & history
    // -----------------------------------------------------------------

    pub fn set_tooltip(
        &mut self,
        tooltip: Entity<crate::components::tooltip::TooltipController>,
    ) {
        self.tooltip = Some(tooltip);
    }

    pub fn has_tooltip(&self) -> bool {
        self.tooltip.is_some()
    }

    pub fn alt_screen_active(&self) -> bool {
        self.session.alt_screen_active()
    }

    pub fn pane_state(&self) -> (bool, bool, bool) {
        (self.multi_pane, self.pane_active, self.pane_sync_input)
    }

    pub fn set_pane_state(&mut self, multi_pane: bool, active: bool, sync_input: bool) {
        let multi_changed = self.multi_pane != multi_pane;
        self.multi_pane = multi_pane;
        self.pane_active = active;
        self.pane_sync_input = sync_input;
        if multi_changed {
            let blocks_ui_active = self.is_blocks_ui_active();
            self.blocks
                .set_top_clearance(multi_pane, self.search_visible, blocks_ui_active);
        }
    }

    /// Ensure the active focus handle for this terminal view is ready: when
    /// Blocks Mode UI is active, lazily initializes the Blocks composer's
    /// `InputState` and invokes its `.focus(window, cx)` so the cursor blinks
    /// immediately on newly opened tabs and freshly split panes.
    pub fn ensure_blocks_focus_handle(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FocusHandle {
        let blocks_ui_active =
            crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
                && !self.session.alt_screen_active();
        if blocks_ui_active {
            self.blocks_ui_was_active = true;
            blocks::focus_blocks_input(&mut self.blocks, window, cx)
        } else {
            self.focus_handle.clone()
        }
    }

    fn blocks_engine_prefs(&self) -> blocks::BlockEnginePrefs {
        crabport_core::config::with(|cfg| blocks::BlockEnginePrefs {
            max_blocks: cfg.blocks.max_blocks,
            auto_collapse_previous: cfg.blocks.auto_collapse_previous,
            auto_collapse_line_threshold: cfg.blocks.auto_collapse_line_threshold,
        })
    }

    /// Insert text (e.g. from the History / Snippets panel or clipboard paste):
    /// appends into the Blocks composer input and focuses it when Blocks Mode UI is
    /// active, or writes raw bytes straight to the PTY in classic / TUI mode.
    pub fn insert_text_or_write(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        let blocks_ui_active =
            crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
                && !self.session.alt_screen_active();
        if blocks_ui_active {
            let input_state = blocks::ensure_blocks_input_state(&mut self.blocks, window, cx);
            self.blocks_ui_was_active = true;
            let current = input_state.read(cx).value().to_string();
            let next = if current.is_empty() {
                text.to_string()
            } else {
                format!("{current}{text}")
            };
            self.blocks.clear_output_selection();
            let end = next.len();
            input_state.update(cx, |state, cx| {
                state.set_value(next, window, cx);
                state.set_selected_range(end..end, cx);
            });
            let _ = blocks::focus_blocks_input(&mut self.blocks, window, cx);
            cx.notify();
        } else {
            self.session.write_raw(text.as_bytes());
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Execute a command (e.g. from the Snippets panel Run button): creates a
    /// live Blocks Command Block when Blocks Mode UI is active, or writes the line
    /// with `\r` to the PTY otherwise.
    pub fn run_command_or_write(
        &mut self,
        cmd: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let blocks_ui_active =
            crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
                && !self.session.alt_screen_active();
        if blocks_ui_active {
            let fh = self.ensure_blocks_focus_handle(window, cx);
            window.focus(&fh, cx);
            self.run_blocks_command(cmd, cx);
        } else {
            self.session.write_raw(format!("{cmd}\r").as_bytes());
            window.focus(&self.focus_handle, cx);
        }
    }

    fn copy_blocks_output_selection(&self, cx: &mut Context<Self>) -> bool {
        if let Some(selected) = self.blocks.selected_output_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            true
        } else {
            false
        }
    }

    fn resolved_blocks_cwd(&self) -> Option<String> {
        self.last_cwd
            .clone()
            .or_else(|| self.blocks.detected_cwd().map(ToOwned::to_owned))
            .or_else(|| self.session.sftp_cwd().map(|p| p.as_str().to_string()))
    }

    fn refresh_blocks_completions(
        &mut self,
        input: &str,
        auto_open: bool,
        cx: &mut Context<Self>,
    ) {
        let (comp_enabled, remote_paths) = crabport_core::config::with(|cfg| {
            (cfg.blocks.completion_enabled, cfg.blocks.remote_path_completion)
        });
        if !comp_enabled {
            self.blocks.completion.reset();
            return;
        }
        let session_cmds = self.blocks.engine.session_commands();
        let history = self.session.command_history();
        let cwd = self.resolved_blocks_cwd();
        let local_home = dirs::home_dir();
        let is_remote = !self.remote_host.is_empty();
        let remote_sftp_cwd = self.session.sftp_cwd();
        let remote_entries: Vec<blocks::RemoteEntryHint> = if is_remote {
            self.session
                .sftp_entries()
                .map(|entries| {
                    entries
                        .iter()
                        .map(|e| blocks::RemoteEntryHint {
                            name: e.name.clone(),
                            is_dir: e.is_dir,
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let remote_dir = remote_sftp_cwd
            .as_ref()
            .filter(|_| !remote_entries.is_empty())
            .map(|dir| (dir.as_str(), remote_entries.as_slice()));

        let local_avail = if !is_remote {
            Some(blocks::local_available_commands())
        } else {
            if self.blocks.remote_available_commands.is_none()
                && !self.blocks.remote_commands_probe_started
                && self.session.allow_exec_capture()
            {
                self.probe_remote_commands_for_completion(cx);
            }
            None
        };
        let available_commands = if is_remote {
            self.blocks.remote_available_commands.as_deref()
        } else {
            local_avail.as_deref()
        };

        let host_cmd_desc = t!("terminal.blocks_comp_local").to_string();
        let snippets: Vec<blocks::SnippetHint> = crate::app_state::AppState::snippets(cx)
            .iter()
            .map(|s| blocks::SnippetHint {
                name: s.name.clone(),
                command: s.command.clone(),
                favorite: s.favorite,
            })
            .collect();
        let ctx = blocks::CompletionContext {
            session_commands: &session_cmds,
            history: &history,
            snippets: &snippets,
            cwd: cwd.as_deref(),
            local_home: local_home.as_deref(),
            is_remote,
            remote_path_completion: remote_paths && self.session.allow_exec_capture(),
            remote_dir,
            available_commands,
            host_cmd_description: Some(&host_cmd_desc),
        };
        let needed = self.blocks.completion.update(input, &ctx, auto_open);
        self.blocks.reset_comp_scroll();
        if let Some(needed_dir) = needed {
            self.probe_remote_dir_for_completion(needed_dir, cx);
        }
    }

    /// Probe installed executables in the remote SSH host's `$PATH` once per
    /// session so Blocks command completions only suggest tools that exist on
    /// that remote machine.
    fn probe_remote_commands_for_completion(&mut self, cx: &mut Context<Self>) {
        if !self.session.allow_exec_capture() || self.blocks.remote_commands_probe_started {
            return;
        }
        self.blocks.remote_commands_probe_started = true;
        let rx = self.session.exec_capture(
            blocks::build_remote_commands_probe(),
            Duration::from_secs(4),
            crabport_terminal::terminal::ExecCancel::default(),
        );
        cx.spawn(async move |this, cx| {
            let received = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if let Some(out) = received {
                    let parsed = blocks::parse_remote_commands_output(&out.output);
                    if !parsed.is_empty() {
                        tracing::debug!(
                            host = %view.remote_host,
                            count = parsed.len(),
                            "blocks remote host PATH commands cached"
                        );
                        view.blocks.remote_available_commands = Some(Arc::new(parsed));
                        if let Some(input_state) = view.blocks.input_state.as_ref() {
                            let live = input_state.read(cx).value().to_string();
                            if !live.trim().is_empty() && view.blocks.completion.open {
                                view.refresh_blocks_completions(&live, true, cx);
                            }
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Run a lightweight out-of-band `ls -1Ap` on the remote SSH host so
    /// typing `cd /` or `ls /etc/` populates live directory completions
    /// without touching the interactive shell or SFTP panel.
    fn probe_remote_dir_for_completion(&self, target_dir: String, cx: &mut Context<Self>) {
        if !self.session.allow_exec_capture() {
            return;
        }
        let cmd = blocks::build_remote_ls_command(&target_dir);
        let rx = self.session.exec_capture(
            &cmd,
            Duration::from_secs(2),
            crabport_terminal::terminal::ExecCancel::default(),
        );
        cx.spawn(async move |this, cx| {
            let received = rx.recv().await.ok();
            let _ = this.update(cx, |view, cx| {
                if let Some(out) = received {
                    let entries = blocks::parse_ls_1ap_output(&out.output);
                    view.blocks
                        .completion
                        .insert_remote_dir_entries(target_dir.clone(), entries);
                    if let Some(input_state) = view.blocks.input_state.as_ref() {
                        let live = input_state.read(cx).value().to_string();
                        if !live.trim().is_empty() {
                            view.refresh_blocks_completions(&live, true, cx);
                        }
                    }
                    cx.notify();
                } else {
                    view.blocks.completion.clear_pending_remote_dir(&target_dir);
                }
            });
        })
        .detach();
    }

    pub(crate) fn on_blocks_draft_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.syncing_blocks_draft {
            return;
        }
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        let text = input_state.read(cx).value().to_string();
        self.blocks.clear_output_selection();
        self.blocks.engine.reset_history_cursor();

        // Typing `/agent ` (exact `/agent` token followed by whitespace)
        // promotes directly into pinned Agent mode; `/agent1` or bare `/agent`
        // without trailing space never triggers it.
        if !self.blocks.agent_mode
            && let Some(rest) = blocks::strip_agent_trigger(&text)
        {
            let rest_owned = rest.to_string();
            let end = rest_owned.len();
            self.blocks.enter_agent_mode();
            self.syncing_blocks_draft = true;
            input_state.update(cx, |state, cx| {
                state.set_value(rest_owned, window, cx);
                state.set_selected_range(end..end, cx);
                state.focus(window, cx);
            });
            self.syncing_blocks_draft = false;
            cx.notify();
            return;
        }

        if self.blocks.agent_mode {
            self.blocks.completion.dismiss();
            cx.notify();
            return;
        }

        let auto_open = if self.blocks.suppress_auto_open_once {
            self.blocks.suppress_auto_open_once = false;
            false
        } else {
            true
        };
        self.refresh_blocks_completions(&text, auto_open, cx);
        if let Some(cb) = self.on_blocks_sync.clone() {
            cb(blocks::BlockSyncMsg::Draft(text), window, cx);
        }
        cx.notify();
    }

    fn apply_blocks_completion_item(
        &mut self,
        insert_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        // Accepting `/agent` from completion enters pinned Agent mode directly.
        if !self.blocks.agent_mode
            && matches!(insert_text.trim(), "/agent")
        {
            self.blocks.enter_agent_mode();
            self.syncing_blocks_draft = true;
            input_state.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.focus(window, cx);
            });
            self.syncing_blocks_draft = false;
            cx.notify();
            return;
        }
        let end = insert_text.len();
        input_state.update(cx, |state, cx| {
            state.set_value(insert_text.clone(), window, cx);
            state.set_selected_range(end..end, cx);
            state.focus(window, cx);
        });
        if let Some(cb) = self.on_blocks_sync.clone() {
            cb(blocks::BlockSyncMsg::Draft(insert_text.clone()), window, cx);
        }
        // `TextareaState::set_value` suppresses `InputEvent::Change`, so
        // refresh completions explicitly right after applying the item. That
        // lets chained completions (e.g. `ls Downlo` → `ls Downloads/` →
        // listing entries inside `Downloads/`) work seamlessly on repeated
        // Tab / Right-Arrow presses, while automatically closing the popup
        // when no further candidates remain.
        self.refresh_blocks_completions(&insert_text, true, cx);
        cx.notify();
    }

    fn accept_blocks_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.blocks.completion.selected_item().cloned() {
            self.apply_blocks_completion_item(item.insert_text, window, cx);
        } else if let Some(input_state) = self.blocks.input_state.as_ref() {
            let text = input_state.read(cx).value().to_string();
            self.refresh_blocks_completions(&text, true, cx);
            cx.notify();
        }
    }

    /// Called when the user moved selection in the completion popup via `↑`/`↓`
    /// and then pressed `Enter`: fills the selected completion and immediately
    /// executes it.
    fn confirm_and_run_blocks_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.blocks.completion.selected_item().cloned() else {
            self.submit_blocks_input(window, cx);
            return;
        };
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        self.blocks.completion.reset();
        self.syncing_blocks_draft = true;
        input_state.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        self.syncing_blocks_draft = false;
        if let Some(cb) = self.on_blocks_sync.clone() {
            cb(blocks::BlockSyncMsg::Draft(String::new()), window, cx);
        }
        self.run_blocks_command(&item.insert_text, cx);
    }

    fn pick_blocks_completion(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(item) = self.blocks.completion.items.get(idx).cloned() {
            self.apply_blocks_completion_item(item.insert_text, window, cx);
        }
    }

    pub(crate) fn submit_blocks_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        let cmd = input_state.read(cx).value().to_string();

        // While pinned in Agent mode, all inputs from the bottom composer flow
        // into the single active Agent block until the user exits Agent mode.
        if self.blocks.agent_mode {
            let trimmed = cmd.trim();
            if trimmed.is_empty() && self.blocks.agent_attached_files.is_empty() {
                if let Some(agent_ent) = self
                    .blocks
                    .active_agent_block_id
                    .and_then(|id| self.blocks.agent_blocks.get(&id))
                    .cloned()
                    && agent_ent.read(cx).has_queued()
                {
                    cx.defer(move |cx| {
                        agent_ent.update(cx, |v, cx| v.send_queued_cancel_run(cx));
                    });
                }
                return;
            }
            self.blocks.completion.reset();
            self.blocks.context_picker_open = false;
            self.blocks.model_combo_open = false;
            self.syncing_blocks_draft = true;
            input_state.update(cx, |state, cx| {
                state.set_value("", window, cx);
            });
            self.syncing_blocks_draft = false;

            let raw_prompt = match blocks::parse_slash_command(trimmed) {
                Some(blocks::BlockSlashCommand::Agent { prompt }) => prompt,
                None => trimmed.to_string(),
            };
            let prompt = self.blocks.agent_attached_files.take_as_markdown(&raw_prompt);
            if !prompt.trim().is_empty() {
                self.send_blocks_agent_prompt(prompt, cx);
            }
            cx.notify();
            return;
        }

        if cmd.trim().is_empty() && self.blocks.agent_attached_files.is_empty() {
            return;
        }
        self.blocks.completion.reset();
        self.syncing_blocks_draft = true;
        input_state.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.syncing_blocks_draft = false;
        if let Some(cb) = self.on_blocks_sync.clone() {
            cb(blocks::BlockSyncMsg::Draft(String::new()), window, cx);
        }
        // Intercept registered Blocks slash commands (e.g. `/agent <prompt>`)
        // before forwarding to the shell PTY.
        if let Some(slash_cmd) = blocks::parse_slash_command(&cmd) {
            let handled = self
                .on_blocks_slash_command
                .as_ref()
                .is_some_and(|cb| cb(self.count, slash_cmd.clone(), window, cx));
            if !handled {
                match slash_cmd {
                    blocks::BlockSlashCommand::Agent { prompt } => {
                        self.blocks.enter_agent_mode();
                        let combined = self.blocks.agent_attached_files.take_as_markdown(&prompt);
                        if !combined.trim().is_empty() {
                            self.send_blocks_agent_prompt(combined, cx);
                        }
                    }
                }
            }
            cx.notify();
            return;
        }
        self.run_blocks_command(&cmd, cx);
    }

    /// Exit Blocks Agent mode and convert any attached file badges back into
    /// shell-quoted filesystem paths in the composer input box.
    fn exit_blocks_agent_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let attached = self.blocks.agent_attached_files.take_all();
        self.blocks.exit_agent_mode();
        self.restore_agent_files_into_input(attached, window, cx);
        blocks::focus_blocks_input(&mut self.blocks, window, cx);
    }

    /// Convert local file badges back into shell-quoted paths inside the
    /// Blocks composer input (used whenever leaving Agent mode).
    fn restore_agent_files_into_input(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        let formatted = crate::clipboard::format_paths_for_paste(
            &paths,
            crate::clipboard::PasteContext::Shell,
        );
        if formatted.is_empty() {
            return;
        }
        self.syncing_blocks_draft = true;
        input_state.update(cx, |state, cx| {
            let cur = state.value().to_string();
            let next = if cur.is_empty() {
                formatted
            } else if cur.ends_with([' ', '\t', '\n']) {
                format!("{cur}{formatted}")
            } else {
                format!("{cur} {formatted}")
            };
            let end = next.len();
            state.set_value(next, window, cx);
            state.set_selected_range(end..end, cx);
        });
        self.syncing_blocks_draft = false;
    }

    /// Build the wire payload & typed display chips for any terminal blocks
    /// (native shell blocks or prior inline Agent blocks) explicitly attached
    /// as context in the bottom composer, consuming the one-shot selection.
    fn consume_attached_agent_context(
        &mut self,
        prompt: &str,
        cx: &App,
    ) -> (String, Vec<block_agent::AttachedContextChip>) {
        const MAX_CHARS_PER_BLOCK: usize = 24_000;
        let ids: Vec<u64> = std::mem::take(&mut self.blocks.agent_context_block_ids);
        if ids.is_empty() {
            return (prompt.to_string(), Vec::new());
        }
        let mut chips: Vec<block_agent::AttachedContextChip> = Vec::new();
        let mut sections: Vec<String> = Vec::new();
        for bid in ids {
            let Some(block) = self.blocks.blocks().iter().find(|b| b.id == bid) else {
                continue;
            };
            let (is_agent_blk, mut body) =
                if let Some(agent_ent) = self.blocks.agent_blocks.get(&bid) {
                    (true, agent_ent.read(cx).plain_transcript())
                } else {
                    (false, block.plain_output())
                };
            chips.push(block_agent::AttachedContextChip {
                is_agent: is_agent_blk,
                label: block.command.clone().into(),
            });
            if body.chars().count() > MAX_CHARS_PER_BLOCK {
                let tail: String = body
                    .chars()
                    .rev()
                    .take(MAX_CHARS_PER_BLOCK)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                body = format!("[...earlier lines omitted for brevity...]\n{tail}");
            }
            let status_str = match block.status {
                blocks::BlockStatus::Running => "running".to_string(),
                blocks::BlockStatus::Success => "exit 0".to_string(),
                blocks::BlockStatus::Failed(code) => format!("exit {code}"),
                blocks::BlockStatus::Done => "done".to_string(),
            };
            if is_agent_blk {
                sections.push(format!(
                    "### Agent Block: `{}` (cwd: {})\n{}\n",
                    block.command,
                    if block.cwd.is_empty() {
                        "-"
                    } else {
                        block.cwd.as_str()
                    },
                    body.trim_end(),
                ));
            } else {
                sections.push(format!(
                    "### Command: `{}` (cwd: {}, status: {})\n```\n{}\n```",
                    block.command,
                    if block.cwd.is_empty() {
                        "-"
                    } else {
                        block.cwd.as_str()
                    },
                    status_str,
                    body.trim_end(),
                ));
            }
        }
        if sections.is_empty() {
            return (prompt.to_string(), Vec::new());
        }
        let wire = format!(
            "<selected_terminal_blocks>\n{}\n</selected_terminal_blocks>\n\n{}",
            sections.join("\n\n"),
            prompt
        );
        (wire, chips)
    }

    /// Route an Agent prompt from the bottom input composer into the single
    /// active Agent block (creating it on the first prompt of this Agent
    /// session, and appending all follow-up prompts into that same block).
    fn send_blocks_agent_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        let (wire_text, context_chips) = self.consume_attached_agent_context(&prompt, cx);

        if let Some(active_id) = self.blocks.active_agent_block_id
            && let Some(agent_view) = self.blocks.agent_blocks.get(&active_id).cloned()
        {
            if let Some(b) = self
                .blocks
                .engine
                .blocks
                .iter_mut()
                .find(|b| b.id == active_id)
            {
                b.collapsed = false;
            }
            self.blocks.set_selected_block(Some(active_id));
            self.blocks.engine.pending_scroll_bottom = true;
            cx.defer(move |cx| {
                agent_view.update(cx, |view, cx| {
                    view.send_user_message(prompt, wire_text, context_chips, cx);
                });
            });
            return;
        }

        let (badges, clean_body) = crate::views::panel::ai::parse_local_file_links(&prompt);
        let header_summary = if !clean_body.is_empty() {
            clean_body
        } else if !badges.is_empty() {
            badges
                .iter()
                .map(|b| b.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            prompt.clone()
        };
        let header_cmd = format!("/agent {header_summary}");
        self.launch_inline_agent_block(header_cmd, prompt, wire_text, context_chips, cx);
    }

    /// Create a single multi-turn inline `/agent` block where the initial
    /// prompt, all subsequent follow-up inputs (submitted from the bottom
    /// composer), and every tool authorization card live together.
    fn launch_inline_agent_block(
        &mut self,
        raw_cmd: String,
        display_prompt: String,
        wire_prompt: String,
        context_chips: Vec<block_agent::AttachedContextChip>,
        cx: &mut Context<Self>,
    ) {
        let cwd = self.resolved_blocks_cwd().unwrap_or_default();
        let prefs = self.blocks_engine_prefs();
        let session = self.ai_session_factory.as_ref().and_then(|f| f(cx));
        let Some(session) = session else {
            self.blocks.engine.push_synthetic_block(
                blocks::BlockKind::Agent,
                raw_cmd,
                cwd,
                vec![blocks::BlockLine {
                    spans: vec![blocks::BlockSpan {
                        text: t!("terminal.blocks_agent_unavailable").to_string(),
                        fg: crate::color::text_muted(),
                        bg: None,
                        bold: false,
                        italic: true,
                        underline: false,
                        hyperlink: None,
                    }],
                }],
                blocks::BlockStatus::Failed(1),
                prefs.max_blocks,
            );
            self.blocks.prune_evicted_blocks(cx);
            return;
        };

        let initial_status = if display_prompt.trim().is_empty() {
            blocks::BlockStatus::Done
        } else {
            blocks::BlockStatus::Running
        };
        let block_id = self.blocks.engine.push_synthetic_block(
            blocks::BlockKind::Agent,
            raw_cmd,
            cwd,
            Vec::new(),
            initial_status,
            prefs.max_blocks,
        );
        self.blocks.prune_evicted_blocks(cx);
        self.blocks.active_agent_block_id = Some(block_id);

        let pane_id = self.count;
        let weak_self = cx.entity().downgrade();
        let weak_for_focus = weak_self.clone();
        let on_status: Rc<dyn Fn(blocks::BlockStatus, &mut App)> = Rc::new(move |status, cx| {
            let _ = weak_self.update(cx, |this, cx| {
                if this
                    .blocks
                    .engine
                    .update_synthetic_block_status(block_id, status)
                {
                    cx.notify();
                }
            });
        });
        let on_focus: Rc<dyn Fn(&mut App)> = Rc::new(move |cx| {
            let _ = weak_for_focus.update(cx, |this, cx| {
                this.notify_pane_focused(cx);
                this.blocks.set_selected_block(Some(block_id));
                cx.notify();
            });
        });

        let outer_scroll = self.blocks.scroll_handle.clone();
        let agent_view = cx.new(|cx| {
            block_agent::BlockAgentView::new(
                pane_id,
                block_id,
                session,
                outer_scroll,
                Some(on_status),
                Some(on_focus),
                cx,
            )
        });
        let agent_for_start = agent_view.clone();
        self.blocks.agent_blocks.insert(block_id, agent_view);
        // Defer starting the initial prompt until after `TerminalView`'s
        // mutable update finishes so `snapshot_tab_terminals` can safely read
        // all panes in the tab without re-entering this `TerminalView`.
        cx.defer(move |cx| {
            agent_for_start.update(cx, |view, cx| {
                view.send_user_message(display_prompt, wire_prompt, context_chips, cx);
            });
        });
    }

    fn fetch_blocks_agent_models(&mut self, provider_id: String, cx: &mut Context<Self>) {
        let ai_cfg = crabport_core::config::snapshot().ai;
        let Some(entry) = ai_cfg.providers.iter().find(|p| p.id == provider_id) else {
            return;
        };
        let Some(provider) = crate::ai::resolve_entry(cx, entry) else {
            return;
        };
        self.blocks.model_fetching_count += 1;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = smol::unblock(move || provider.list_models()).await;
            let _ = this.update(cx, |view, cx| {
                view.blocks.model_fetching_count =
                    view.blocks.model_fetching_count.saturating_sub(1);
                if let Ok(models) = result {
                    let mut fetched_windows: Vec<(String, usize)> = Vec::new();
                    for model in &models {
                        if let Some(window) = model.context_window {
                            fetched_windows.push((model.id.clone(), window));
                        }
                    }
                    let mut ids: Vec<String> = models.into_iter().map(|m| m.id).collect();
                    ids.sort();
                    ids.dedup();
                    crate::views::panel::ai::record_model_catalog(
                        &provider_id,
                        &ids,
                        &fetched_windows,
                    );
                    view.blocks.models_by_provider.insert(provider_id, ids);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_blocks_command(&mut self, cmd: &str, cx: &mut Context<Self>) {
        if let Some(blocks::BlockSlashCommand::Agent { prompt }) = blocks::parse_slash_command(cmd)
        {
            self.blocks.enter_agent_mode();
            self.blocks.active_agent_block_id = None;
            if !prompt.trim().is_empty() {
                self.send_blocks_agent_prompt(prompt, cx);
            }
            cx.notify();
            return;
        }
        let cwd_hint = self.resolved_blocks_cwd();
        let prefs = self.blocks_engine_prefs();
        if let Some(bytes) = self
            .blocks
            .submit_command(cmd, cwd_hint.as_deref(), &self.session, prefs)
        {
            self.blocks_bridge
                .sync_snapshot(self.blocks.blocks(), self.blocks.selected_block());
            if let Some(cb) = self.on_user_input.clone() {
                cx.defer(move |cx| {
                    cb(&bytes, cx);
                });
            }
            self.needs_repaint.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn navigate_blocks_history(
        &mut self,
        older: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input_state) = self.blocks.input_state.clone() else {
            return;
        };
        let current = input_state.read(cx).value().to_string();
        // Use the shell's true chronological history (this session's executed
        // commands + `~/.zsh_history` / `~/.bash_history` / remote history)
        // rather than the SQLite-mixed History panel list so Up/Down matches
        // pressing Up/Down in the terminal itself.
        let history = self.session.shell_history();
        if let Some(next_text) = self.blocks.navigate_history(older, &current, &history) {
            self.blocks.completion.dismiss();
            self.blocks.suppress_auto_open_once = true;
            let end = next_text.len();
            input_state.update(cx, |state, cx| {
                state.set_value(next_text, window, cx);
                state.set_selected_range(end..end, cx);
            });
            cx.notify();
        }
    }

    fn resolve_keystroke(
        keystroke: &Keystroke,
        bindings: &[keybind::Binding],
    ) -> Option<KeyAction> {
        if let Some(action) = keybind::resolve(keystroke, bindings) {
            return Some(action.clone());
        }
        // NOTE: plain printable characters (no modifiers) are intentionally
        // NOT converted to `KeyAction::Bytes` here. They are delivered to the
        // PTY via the IME input handler (`EntityInputHandler::replace_text_in_range`)
        // instead, which is the only way to make CJK IME composition work on
        // macOS: the platform intercepts the keydown and routes it through
        // `NSTextInputClient`, calling `setMarkedText:` while composing and
        // `insertText:` on commit. If we wrote the raw `key_char` here we
        // would (a) double-write on plain English key-repeat and (b) break
        // IME composition entirely because the key would never reach the
        // input context.
        None
    }

    fn copy_selected_text(session: &Arc<TerminalSession>, sel: &Selection) -> String {
        session.with_term(|term| {
            // Selection rows are stored as absolute grid lines, so they stay
            // anchored to the text regardless of the current display_offset.
            // `extract_selection_text` skips `WIDE_CHAR_SPACER` /
            // `LEADING_WIDE_CHAR_SPACER` cells so CJK characters don't copy
            // with phantom spaces between them.
            crate::views::terminal::selection::extract_selection_text(term.grid(), sel)
        })
    }

    // -----------------------------------------------------------------
    // Font settings reload
    // -----------------------------------------------------------------

    /// Re-read the terminal font settings from `config.toml` and recompute
    /// the cached `font_size` / `line_height` / `cell_width`. Clears the
    /// shaped-glyph LRU so the next repaint reshapes every line with the new
    /// metrics, and forces a PTY resize so the new cell size maps to the
    /// right `cols`/`rows` for the current viewport.
    ///
    /// Call this after mutating `config.appearance.terminal` (e.g. from the
    /// Settings window or the in-terminal zoom shortcuts).
    pub fn reload_font_settings(&mut self, cx: &mut Context<Self>) {
        let metrics = TerminalMetrics::from_config(cx);
        let changed = self.font_size != metrics.font_size
            || self.line_height != metrics.line_height
            || self.cell_width != metrics.cell_width;
        self.font_size = metrics.font_size;
        self.line_height = metrics.line_height;
        self.cell_width = metrics.cell_width;
        // Record the config we just applied so the render-entry auto-check
        // doesn't redundantly re-derive metrics on the next frame.
        let family = crate::views::terminal::fonts::font_family();
        let size = crabport_core::config::snapshot()
            .appearance
            .terminal
            .effective_font_size();
        self.applied_font_signature = Some((family, size));
        if changed {
            // Drop cached shaped lines — they were laid out for the old
            // font/size and would render at the wrong width.
            self.render_cache.lock().shaped.clear();
            // Invalidate last_bounds so the prepaint step re-runs the
            // cols/rows resize with the new cell metrics.
            *self.last_bounds.lock() = None;
            *self.last_resized_grid.lock() = None;
            self.needs_repaint
                .store(true, std::sync::atomic::Ordering::Release);
        }
        cx.notify();
    }

    // -----------------------------------------------------------------
    // Search
    // -----------------------------------------------------------------

    /// True when Blocks UI is currently displayed (Blocks mode enabled in
    /// config and no full-screen TUI holds `ALT_SCREEN`).
    pub fn is_blocks_ui_active(&self) -> bool {
        crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
            && !self.session.alt_screen_active()
    }

    pub fn blocks_search_filter(&self) -> bool {
        self.blocks_search_filter
    }

    pub fn toggle_blocks_search_filter(&mut self, cx: &mut Context<Self>) {
        self.blocks_search_filter = !self.blocks_search_filter;
        if self.is_blocks_ui_active() {
            self.recompute_matches(cx);
            self.blocks_search_active = if self.blocks_search_matches.is_empty() {
                None
            } else {
                Some(0)
            };
            if let Some(idx) = self.blocks_search_active {
                self.activate_match(idx, cx);
                return;
            }
        }
        cx.notify();
    }

    /// True when the top-right classic-terminal search overlay is visible on
    /// this pane (false in Blocks mode, where search renders inside the block).
    pub fn pane_top_search_visible(&self) -> bool {
        self.search_visible && !self.is_blocks_ui_active()
    }

    /// Resolve the block id that a Blocks-mode search should target: the
    /// currently selected block (Shell OR Agent), falling back to the latest block.
    fn resolve_blocks_search_target(&self) -> Option<u64> {
        self.blocks
            .selected_block()
            .filter(|id| self.blocks.blocks().iter().any(|b| b.id == *id))
            .or_else(|| self.blocks.blocks().last().map(|b| b.id))
    }

    /// Toggle the search overlay open/closed.
    ///
    /// - Classic terminal mode: toggles the per-pane top-right search bar.
    /// - Blocks mode: toggles per-block search inside the selected (or latest)
    ///   block; if search is already open on a different block, moves search to
    ///   the newly selected block instead of closing.
    pub fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_blocks_ui_active() {
            let target = self.resolve_blocks_search_target();
            if self.search_visible {
                if target.is_none() || self.blocks_search_block_id == target {
                    self.close_search(window, cx);
                } else {
                    self.open_search(window, cx);
                }
            } else if target.is_some() {
                self.open_search(window, cx);
            }
            return;
        }
        if self.search_visible {
            self.close_search(window, cx);
        } else {
            self.open_search(window, cx);
        }
    }

    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let blocks_active = self.is_blocks_ui_active();
        if blocks_active {
            let Some(target_id) = self.resolve_blocks_search_target() else {
                return;
            };
            self.blocks_search_block_id = Some(target_id);
            self.blocks.set_selected_block(Some(target_id));
            if let Some(b) = self
                .blocks
                .engine
                .blocks
                .iter_mut()
                .find(|b| b.id == target_id)
            {
                b.collapsed = false;
            }
            // Only scroll to the target block if it is currently off-screen;
            // if the user is already reading partway down a tall block, keep
            // their scroll position and let the sticky Ctrl+F bar pin at top.
            if !self.blocks.is_block_visible_in_viewport(target_id) {
                self.blocks.scroll_to_block(target_id);
            }
        } else {
            self.blocks_search_block_id = None;
        }

        if self.search_state.is_none() {
            let state = cx.new(|cx| {
                gpui_component::input::InputState::new(window, cx)
                    .placeholder(t!("terminal.search.placeholder"))
            });
            // Subscribe to query changes + Enter key so we recompute matches
            // and navigate on Enter / Shift+Enter.
            cx.subscribe(
                &state,
                |this, input, event: &gpui_component::input::InputEvent, cx| match event {
                    gpui_component::input::InputEvent::Change { .. } => {
                        let new_query = input.read(cx).value().to_string();
                        this.on_search_query_changed(&new_query, cx);
                    }
                    gpui_component::input::InputEvent::PressEnter { secondary, .. } => {
                        let dir = if *secondary {
                            search::SearchDirection::Prev
                        } else {
                            search::SearchDirection::Next
                        };
                        this.advance_match(dir, cx);
                    }
                    _ => {}
                },
            )
            .detach();
            self.search_state = Some(state);
        }
        self.search_visible = true;
        // Blocks search renders inside the target block, so top feed clearance
        // only depends on multi-pane mode.
        self.blocks
            .set_top_clearance(self.multi_pane, false, blocks_active);
        // Clear any selection so the search highlights are the only overlay.
        *self.selection.lock() = None;
        self.blocks.clear_output_selection();
        if let Some(state) = &self.search_state {
            // Focus the search input so typing goes straight into the query.
            state.focus_handle(cx).focus(window, cx);
            let existing = state.read(cx).value().to_string();
            if !existing.is_empty() {
                self.search_query = existing;
                self.select_initial_match(cx);
                return;
            }
        }
        cx.notify();
    }

    pub fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_visible = false;
        // Clear matches so highlights disappear.
        self.search_matches.clear();
        self.search_active = None;
        self.blocks_search_block_id = None;
        self.blocks_search_matches.clear();
        self.blocks_search_active = None;
        self.blocks_search_filter = false;
        self.search_query.clear();
        let blocks_active = self.is_blocks_ui_active();
        self.blocks
            .set_top_clearance(self.multi_pane, false, blocks_active);
        // Return keyboard focus to the active terminal input (Blocks composer
        // when in Blocks mode, classic PTY focus handle otherwise).
        if blocks_active {
            blocks::focus_blocks_input(&mut self.blocks, window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Recompute matches for a new query, then select the first match
    /// closest to the current cursor position.
    ///
    /// Debounced: the scan walks the entire grid (scrollback included) under
    /// the terminal lock, so running it on every keystroke both burns CPU and
    /// stalls PTY parsing while it holds the lock. Typing fast now produces
    /// one scan per pause instead of one per character; Enter flushes the
    /// pending query immediately (see [`Self::flush_pending_search`]).
    fn on_search_query_changed(&mut self, query: &str, cx: &mut Context<Self>) {
        const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);
        self.search_query = query.to_string();
        if self.is_blocks_ui_active() {
            // Blocks search runs in memory on captured block lines — update
            // immediately without waiting for PTY lock debounce so filtering
            // feels crisp and instantaneous.
            self.search_debounce = self.search_debounce.wrapping_add(1);
            self.select_initial_match(cx);
            return;
        }
        self.search_debounce = self.search_debounce.wrapping_add(1);
        let generation = self.search_debounce;
        let entity = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            smol::Timer::after(SEARCH_DEBOUNCE).await;
            let _ = entity.update(cx, |this, cx| {
                if this.search_debounce != generation {
                    // Superseded by newer input.
                    return;
                }
                this.select_initial_match(cx);
            });
        })
        .detach();
        // Repaint immediately so the query text shows even before the scan.
        cx.notify();
    }

    /// Run the search for the current query and select the first match
    /// closest to the cursor.
    fn select_initial_match(&mut self, cx: &mut Context<Self>) {
        self.recompute_matches(cx);
        if self.is_blocks_ui_active() {
            self.blocks_search_active = if self.blocks_search_matches.is_empty() {
                None
            } else {
                Some(0)
            };
            if let Some(idx) = self.blocks_search_active {
                self.activate_match(idx, cx);
            } else {
                cx.notify();
            }
            return;
        }
        self.search_active = self.compute_initial_active();
        if let Some(idx) = self.search_active {
            self.activate_match(idx, cx);
        } else {
            cx.notify();
        }
    }

    /// Run any debounced search right now. Called before Enter-driven
    /// navigation, so the user does not have to wait out the debounce for
    /// their just-typed query to be searched.
    fn flush_pending_search(&mut self, cx: &mut Context<Self>) {
        // Bumping the counter invalidates the timer task that is still
        // waiting out the debounce window.
        self.search_debounce = self.search_debounce.wrapping_add(1);
        self.select_initial_match(cx);
    }

    fn current_blocks_sig(&self, cx: &App) -> (usize, u64) {
        let len = self.blocks.blocks().len();
        let target_rev = self
            .blocks_search_block_id
            .map(|id| {
                if let Some(agent_ent) = self.blocks.agent_blocks.get(&id) {
                    agent_ent.read(cx).search_content_rev()
                } else {
                    self.blocks
                        .blocks()
                        .iter()
                        .find(|b| b.id == id)
                        .map_or(0, |b| b.output_rev)
                }
            })
            .unwrap_or(0);
        (len, target_rev)
    }

    /// Re-run the search against the current terminal grid (or the single
    /// targeted block — Shell or Agent — in Blocks mode).
    fn recompute_matches(&mut self, cx: &App) {
        if self.is_blocks_ui_active() {
            self.blocks_search_sig = self.current_blocks_sig(cx);
            if self.search_query.is_empty() {
                self.blocks_search_matches.clear();
                self.blocks_search_active = None;
                return;
            }
            let Some(target_id) = self.blocks_search_block_id else {
                self.blocks_search_matches.clear();
                self.blocks_search_active = None;
                return;
            };
            if let Some(agent_ent) = self.blocks.agent_blocks.get(&target_id) {
                self.blocks_search_matches = agent_ent
                    .read(cx)
                    .search_match_hits(&self.search_query, self.blocks_search_filter);
            } else if let Some(target_block) =
                self.blocks.blocks().iter().find(|b| b.id == target_id)
            {
                self.blocks_search_matches = blocks::compute_block_search_hits(
                    std::slice::from_ref(target_block),
                    &self.search_query,
                    self.blocks_search_filter,
                );
            } else {
                self.blocks_search_matches.clear();
                self.blocks_search_active = None;
                return;
            }
            if let Some(idx) = self.blocks_search_active
                && idx >= self.blocks_search_matches.len()
            {
                self.blocks_search_active = if self.blocks_search_matches.is_empty() {
                    None
                } else {
                    Some(0)
                };
            }
            return;
        }
        if self.search_query.is_empty() {
            self.search_matches.clear();
            self.search_active = None;
            return;
        }
        // Escape regex metacharacters so the query is treated as a literal
        // substring. We don't expose a regex toggle in the UI yet; this keeps
        // it simple and matches the common Ctrl+F expectation.
        let escaped = escape_regex(&self.search_query);
        self.search_matches = self.session.search_matches(&escaped);
        // Clamp the active index.
        if let Some(idx) = self.search_active {
            if idx >= self.search_matches.len() {
                self.search_active = if self.search_matches.is_empty() {
                    None
                } else {
                    Some(0)
                };
            }
        }
    }

    /// Pick the initial active match: the first match whose start line is at
    /// or after the cursor line (searching forward), or 0 if none qualify.
    fn compute_initial_active(&self) -> Option<usize> {
        if self.search_matches.is_empty() {
            return None;
        }
        let (cursor_line, _) = self.session.cursor_point();
        // Find the first match at or after the cursor.
        let idx = self
            .search_matches
            .iter()
            .position(|m| m.start_line >= cursor_line)
            .unwrap_or(0);
        Some(idx)
    }

    /// Advance the active match in the given direction, wrapping around.
    pub fn advance_match(&mut self, dir: search::SearchDirection, cx: &mut Context<Self>) {
        if self.is_blocks_ui_active() {
            if self.blocks_search_matches.is_empty() {
                self.flush_pending_search(cx);
                return;
            }
            let len = self.blocks_search_matches.len();
            let new_idx = match (self.blocks_search_active, dir) {
                (Some(i), search::SearchDirection::Next) => Some((i + 1) % len),
                (Some(i), search::SearchDirection::Prev) => Some((i + len - 1) % len),
                (None, _) => Some(0),
            };
            if let Some(idx) = new_idx {
                self.blocks_search_active = Some(idx);
                self.activate_match(idx, cx);
            }
            return;
        }
        if self.search_matches.is_empty() {
            // Enter right after typing: the debounced scan has not run yet,
            // so run it now rather than ignoring the key.
            self.flush_pending_search(cx);
            return;
        }
        let len = self.search_matches.len();
        let new_idx = match (self.search_active, dir) {
            (Some(i), search::SearchDirection::Next) => Some((i + 1) % len),
            (Some(i), search::SearchDirection::Prev) => Some((i + len - 1) % len),
            (None, _) => Some(0),
        };
        if let Some(idx) = new_idx {
            self.search_active = Some(idx);
            self.activate_match(idx, cx);
        }
    }

    /// Scroll the terminal (or Blocks feed) to the match at `index` and repaint.
    fn activate_match(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.is_blocks_ui_active() {
            if let Some(hit) = self.blocks_search_matches.get(index).cloned() {
                self.blocks.set_selected_block(Some(hit.block_id));
                if let Some(b) = self
                    .blocks
                    .engine
                    .blocks
                    .iter_mut()
                    .find(|b| b.id == hit.block_id)
                {
                    b.collapsed = false;
                }
                if self.blocks.agent_blocks.contains_key(&hit.block_id) {
                    if !self.blocks.is_block_visible_in_viewport(hit.block_id) {
                        self.blocks.scroll_to_block(hit.block_id);
                    }
                } else {
                    self.blocks
                        .scroll_to_block_line(hit.block_id, Some(hit.display_line_idx));
                }
            }
            cx.notify();
            return;
        }
        if let Some(m) = self.search_matches.get(index) {
            self.session.scroll_to_match(m);
            self.needs_repaint
                .store(true, std::sync::atomic::Ordering::Release);
        }
        cx.notify();
    }

    // -----------------------------------------------------------------
    // Search accessors (read by `render_content` to render the search bar
    // as a layout-level row that pushes the toolbar down)
    // -----------------------------------------------------------------

    pub fn search_visible(&self) -> bool {
        self.search_visible
    }

    pub fn search_state(&self) -> Option<&Entity<gpui_component::input::InputState>> {
        self.search_state.as_ref()
    }

    pub fn search_active(&self) -> Option<usize> {
        if self.is_blocks_ui_active() {
            self.blocks_search_active
        } else {
            self.search_active
        }
    }

    pub fn search_match_count(&self) -> usize {
        if self.is_blocks_ui_active() {
            self.blocks_search_matches.len()
        } else {
            self.search_matches.len()
        }
    }
}
// ---- GPUI Render ----

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_paste {
            self.pending_paste = false;
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = crate::clipboard::resolve_clipboard_paste_text(
                    &item,
                    crate::clipboard::PasteContext::Shell,
                    None,
                    _window,
                    cx,
                )
            {
                let blocks_ui_active =
                    crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
                        && !self.session.alt_screen_active();
                if blocks_ui_active {
                    self.insert_text_or_write(&text, _window, cx);
                } else {
                    let bytes = if self.session.bracketed_paste_mode() {
                        keybind::wrap_bracketed_paste(&text)
                    } else {
                        text.into_bytes()
                    };
                    self.session.write(&bytes);
                    if let Some(cb) = self.on_user_input.clone() {
                        cx.defer(move |cx| {
                            cb(&bytes, cx);
                        });
                    }
                }
            }
        }
        if self.pending_copy {
            self.pending_copy = false;
            if let Some(blocks_sel) = self.blocks.selected_output_text() {
                cx.write_to_clipboard(ClipboardItem::new_string(blocks_sel));
            } else {
                let sel = self.selection.lock().clone();
                let text = match sel {
                    Some(ref sel) if !sel.is_empty() => {
                        Self::copy_selected_text(&self.session, sel)
                    }
                    _ => self.session.with_term(|term| {
                        let grid = term.grid();
                        let display_offset = grid.display_offset();
                        let num_cols = grid.columns();
                        let num_lines = grid.screen_lines();
                        let mut result = String::new();
                        for row in 0..num_lines {
                            let grid_row = row as i32 - display_offset as i32;
                            let line_text = crate::views::terminal::selection::extract_row_text(
                                grid, grid_row, 0, num_cols,
                            );
                            let trimmed = line_text.trim_end();
                            if !trimmed.is_empty() || row + 1 < num_lines {
                                result.push_str(trimmed);
                                if row + 1 < num_lines {
                                    result.push('\n');
                                }
                            }
                        }
                        result
                    }),
                };
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }

        // Auto-detect font config changes made elsewhere (e.g. the Settings
        // window). Comparing the cached signature against the live config is
        // cheap, and lets every terminal tab pick up new font settings
        // without requiring an explicit cross-window notification.
        //
        // Reads through `config::with` rather than `config::snapshot()`: this
        // runs on every painted frame, and cloning the whole config (AI
        // provider list included) would churn hundreds of allocations a
        // second. `reload_font_settings` takes the config lock itself, so it
        // has to run after the borrow is released — hence the flag.
        let font_changed = crabport_core::config::with(|cfg| {
            let term = &cfg.appearance.terminal;
            self.applied_font_signature
                .as_ref()
                .is_none_or(|(family, size)| {
                    family != term.effective_font_family() || *size != term.effective_font_size()
                })
        });
        if font_changed {
            self.reload_font_settings(cx);
        }

        // Lazily register focus/blur listeners (only once — a `&mut Window`
        // is required, which we only have inside `render`). These track
        // `is_focused` so the paint callback can render a solid cursor when
        // focused vs. a hollow outline when not focused. On focus we also
        // fire the `on_focused` callback so the app can sync
        // `split_trees[tab].active_pane` to the keyboard-focused pane.
        if self.focus_sub.is_none() {
            let is_focused = self.is_focused.clone();
            let focused_cb = self.on_focused.clone();
            let pane_id = self.count;
            let fh = self.focus_handle.clone();
            let session_focus = self.session.clone();
            let sub_f = cx.on_focus(&fh, _window, move |_this, _window, cx| {
                is_focused.store(true, Ordering::Release);
                // Kitty keyboard protocol: notify the program it gained focus.
                session_focus.report_focus(true);
                if let Some(cb) = &focused_cb {
                    let cb = cb.clone();
                    cx.defer(move |cx| cb(pane_id, cx));
                }
            });
            let is_focused_b = self.is_focused.clone();
            let session_blur = self.session.clone();
            let sub_b = cx.on_blur(&fh, _window, move |_this, _window, _cx| {
                is_focused_b.store(false, Ordering::Release);
                // Kitty keyboard protocol: notify the program it lost focus.
                session_blur.report_focus(false);
            });
            // Re-fetch focus state immediately so the first frame after a
            // focus change (e.g. switching tabs via the app's
            // `window.focus()`) is correct even before a listener fires.
            self.is_focused
                .store(fh.is_focused(_window), Ordering::Release);
            self.focus_sub = Some(gpui::Subscription::join(sub_f, sub_b));
        }

        let session_c = self.session.clone();
        let session = session_c.clone();
        let view_id = self.id;
        let font_size = self.font_size;
        let line_height = self.line_height;
        let cell_width = self.cell_width;
        let focus_handle = self.focus_handle.clone();
        let last_bounds_c = self.last_bounds.clone();
        let last_bounds = last_bounds_c.clone();
        let last_resized_grid = self.last_resized_grid.clone();
        let selection = self.selection.clone();
        let selection_prepaint = selection.clone();
        let selection_c = selection.clone();
        // Paint-closure clones: the resize sync below must run on *every*
        // painted frame (not just on layout), because the frame pump only
        // triggers repaints via `cx.notify()`, which does not re-run layout.
        // Without this, a bounds that shrank without a subsequent relayout
        // would leave the PTY grid locked at the small size forever (text
        // collapses to the top-left corner) until the user resizes the window.
        let session_paint = session_c.clone();
        let last_resized_grid_paint = self.last_resized_grid.clone();
        let selection_paint_resize = selection.clone();
        let render_cache = self.render_cache.clone();
        let render_cache_paint = render_cache.clone();
        let needs_repaint = self.needs_repaint.clone();
        let entity = cx.entity().downgrade();
        let display_offset_atomic = self.display_offset.clone();
        let display_offset_mouse = self.display_offset.clone();
        let display_offset_mouse_move = self.display_offset.clone();
        let display_offset_mouse_up = self.display_offset.clone();
        let history_size_atomic = self.history_size.clone();
        let visible_rows_atomic = self.visible_rows.clone();
        let history_size_sb = self.history_size.clone();
        let scrollbar_handle = self.scrollbar_handle.clone();
        // Clones used by the paint closure to (a) register the IME input
        // handler so the platform can route composition events (Chinese /
        // Japanese / Korean input) to the terminal, and (b) refresh the
        // cached cursor bounds each frame so `bounds_for_range` can position
        // the IME candidate window.
        let marked_text_paint = self.marked_text.clone();
        let cursor_bounds_paint = self.cursor_bounds.clone();
        let entity_input = cx.entity();
        let focus_handle_input = self.focus_handle.clone();
        // Read by the paint callback to render a solid cursor when focused
        // vs. a hollow outline when not focused (no blinking).
        let is_focused_paint = self.is_focused.clone();
        // Cloned into the right-click handler so a right-click inside the
        // terminal pane surfaces a Copy/Paste context menu via the app's
        // global `ContextMenuController`.
        let on_context_menu = self.on_context_menu.clone();
        let pane_id_for_ctx = self.count;
        // Search matches snapshot for the paint callback. Cloned by value so
        // the paint closure has an immutable copy that doesn't fight the
        // render thread for the Vec.
        let search_matches_paint = self.search_matches.clone();
        let search_active_paint = self.search_active;

        let ov = self.overlay.lock();
        let overlay_visible = ov.is_visible();
        let is_fading_out = ov.is_fading_out();
        let is_remote = !self.remote_host.is_empty();
        // Only the overlay block below reads the log, and it renders only
        // while the overlay is up (`is_remote` alone is not enough — a
        // connected session hides it). Cloning the whole log every frame for
        // a hidden overlay meant one `String` copy per entry, per frame, per
        // tab, forever; skip it when nothing will paint it.
        let log_entries: Vec<ConnectionLogEntry> = if is_remote || overlay_visible {
            ov.logs.clone()
        } else {
            Vec::new()
        };
        let current_status = ov.status;
        let spinner_rotation_mrad = ov.spinner_rotation.load(Ordering::Relaxed);
        drop(ov);

        // Blocks Block Mode: when enabled in config and no full-screen TUI
        // (Vim, Neovim, htop, less, tmux) holds `ALT_SCREEN`, render the
        // command-block workspace + modern bottom input composer with a smooth
        // cross-fade + slide transition when entering or exiting Blocks Mode.
        let (blocks_mode, blocks_comp_enabled) = crabport_core::config::with(|cfg| {
            (cfg.appearance.terminal.block_mode, cfg.blocks.completion_enabled)
        });
        let in_alt_screen = self.session.alt_screen_active();
        let blocks_ui_active = blocks_mode && !in_alt_screen;
        let blocks_presence = gpui_animation::presence::Presence::new(
            ElementId::Name(format!("blocks-mode-presence-{}", self.count).into()),
            blocks_ui_active,
            std::time::Duration::from_millis(380),
            crate::motion::EASE_STANDARD,
        )
        .exit(
            std::time::Duration::from_millis(300),
            crate::motion::EASE_STANDARD,
        )
        .sample(_window, cx);

        let mut blocks_transition_overlay: Option<AnyElement> = None;

        if blocks_mode || blocks_presence.is_mounted() {
            if blocks_mode {
                let pending_ext = self.blocks_bridge.take_external_commands();
                if !pending_ext.is_empty() {
                    self.blocks.adopt_external_blocks(pending_ext);
                }
                let prefs = self.blocks_engine_prefs();
                let still_running = self.blocks.sync_from_session(&self.session, prefs);
                let snap_rev = self.blocks.engine.snapshot_rev;
                if snap_rev != self.last_blocks_bridge_rev {
                    self.last_blocks_bridge_rev = snap_rev;
                    self.blocks_bridge
                        .sync_snapshot(self.blocks.blocks(), self.blocks.selected_block());
                }
                if blocks_ui_active && still_running && self.blocks.needs_settle_poll() {
                    _window.request_animation_frame();
                }
            }
            if blocks_presence.is_mounted() {
                let input_state = blocks::ensure_blocks_input_state(&mut self.blocks, _window, cx);
                if blocks_ui_active && !self.blocks_ui_was_active {
                    self.blocks_ui_was_active = true;
                    // Refresh shell history on entry so Blocks ↑/↓ sees any
                    // commands executed in classic terminal mode immediately.
                    self.session.refresh_history();
                    // If the user already typed an unexecuted command at the
                    // classic terminal prompt, carry it into the Blocks
                    // composer and clear the raw PTY line buffer so running it
                    // from Blocks never duplicates the typed prefix.
                    if !self.blocks.has_running_block()
                        && input_state.read(cx).value().is_empty()
                        && let Some(draft) =
                            blocks::extract_unexecuted_prompt_command(&self.session)
                    {
                        let is_local_windows =
                            cfg!(target_os = "windows") && self.remote_host.is_empty();
                        if is_local_windows {
                            // PowerShell PSReadLine / cmd.exe clear-line key.
                            self.session.write_raw(b"\x1b");
                        } else {
                            // Move to end-of-line (Ctrl+E) then kill entire
                            // line (Ctrl+U) across zsh / bash / fish / readline.
                            self.session.write_raw(b"\x05\x15");
                        }
                        self.blocks.suppress_auto_open_once = true;
                        let end = draft.len();
                        input_state.update(cx, |state, cx| {
                            state.set_value(draft, _window, cx);
                            state.set_selected_range(end..end, cx);
                        });
                    }
                    if self.pane_active {
                        blocks::focus_blocks_input(&mut self.blocks, _window, cx);
                    }
                } else if !blocks_ui_active && self.blocks_ui_was_active {
                    self.blocks_ui_was_active = false;
                    if self.pane_active {
                        _window.focus(&focus_handle, cx);
                    }
                }
                self.blocks.flush_scroll_bottom(_window, cx);

                let cwd_label = self.resolved_blocks_cwd().unwrap_or_default();
                let host_label = if self.remote_host.is_empty() {
                    t!("terminal.local_label").to_string()
                } else {
                    self.remote_host.clone()
                };

                let entity_for_blocks = cx.entity();
                let callbacks = blocks::BlocksRenderCallbacks {
                    on_copy_command: Rc::new(|cmd, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
                    }),
                    on_copy_output: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |block_id, cx| {
                            let agent_out = ent
                                .read(cx)
                                .blocks
                                .agent_blocks
                                .get(&block_id)
                                .cloned()
                                .map(|a| a.read(cx).plain_transcript());
                            let out = agent_out.or_else(|| {
                                ent.read(cx)
                                    .blocks
                                    .blocks()
                                    .iter()
                                    .find(|b| b.id == block_id)
                                    .map(|b| b.plain_output())
                            });
                            if let Some(out) = out {
                                cx.write_to_clipboard(ClipboardItem::new_string(out));
                            }
                        }
                    }),
                    on_rerun: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cmd, cx| {
                            ent.update(cx, |this, cx| {
                                this.notify_pane_focused(cx);
                                this.run_blocks_command(&cmd, cx);
                            });
                        }
                    }),
                    on_toggle_collapse: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |block_id, window, cx| {
                            ent.update(cx, |this, cx| {
                                this.notify_pane_focused(cx);
                                // Collapsing the block that hosts the inline
                                // search bar closes search cleanly.
                                if this.search_visible
                                    && this.blocks_search_block_id == Some(block_id)
                                {
                                    this.close_search(window, cx);
                                }
                                this.blocks.toggle_collapse(block_id);
                                cx.notify();
                            });
                        }
                    }),
                    on_select_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |block_id, cx| {
                            ent.update(cx, |this, cx| {
                                this.notify_pane_focused(cx);
                                if this
                                    .blocks
                                    .output_selection
                                    .as_ref()
                                    .is_some_and(|s| s.block_id != block_id)
                                {
                                    this.blocks.clear_output_selection();
                                }
                                this.blocks.set_selected_block(Some(block_id));
                                cx.notify();
                            });
                        }
                    }),
                    on_output_selection: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |ev, window, cx| {
                            ent.update(cx, |this, cx| {
                                let is_begin =
                                    matches!(ev, blocks::BlockOutputSelEvent::Begin { .. });
                                if is_begin {
                                    // `BlockSelectableOutput` stops mouse-down
                                    // propagation to prevent parent drag/focus
                                    // conflicts, so explicitly activate this
                                    // pane as soon as the user clicks output.
                                    this.notify_pane_focused(cx);
                                    window.focus(&this.focus_handle, cx);
                                }
                                let should_refocus_input = this.blocks.apply_output_selection(ev);
                                if should_refocus_input {
                                    blocks::focus_blocks_input(&mut this.blocks, window, cx);
                                } else if this.blocks.has_output_selection() {
                                    window.focus(&this.focus_handle, cx);
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_hover_link: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |source_block_id, next_link, pos, mod_held, cx| {
                            ent.update(cx, |this, cx| {
                                // Ignore clear events from a previously hovered
                                // block after another block has already claimed
                                // hover during the same MouseMove dispatch pass.
                                if next_link.is_none()
                                    && this
                                        .blocks
                                        .hovered_link
                                        .as_ref()
                                        .is_some_and(|h| h.block_id != source_block_id)
                                {
                                    return;
                                }
                                let changed_link = this.blocks.set_hovered_link(next_link.clone());
                                let changed_mod = this.blocks.set_link_modifier_held(mod_held);
                                if let Some(t) = &this.tooltip {
                                    if let Some(link) = &next_link {
                                        let hint = blocks::format_link_tooltip(&link.target);
                                        t.update(cx, |ctrl, cx| ctrl.show(hint, pos, cx));
                                    } else if changed_link {
                                        t.update(cx, |ctrl, cx| ctrl.hide(cx));
                                    }
                                }
                                if changed_link || changed_mod {
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_open_link: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |target, cx| {
                            let tooltip = ent.read(cx).tooltip.clone();
                            if let Some(t) = tooltip {
                                t.update(cx, |ctrl, cx| ctrl.dismiss(cx));
                            }
                            blocks::open_output_link(&target, cx);
                        }
                    }),
                    on_link_modifier_changed: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |held, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.set_link_modifier_held(held) {
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_copy_selection: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| ent.update(cx, |this, cx| this.copy_blocks_output_selection(cx))
                    }),
                    on_interrupt: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            ent.update(cx, |this, cx| {
                                this.write_user_bytes(&[0x03], cx);
                                this.needs_repaint.store(true, Ordering::Release);
                                cx.notify();
                            });
                        }
                    }),
                    on_clear: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                if this.search_visible {
                                    this.close_search(window, cx);
                                }
                                this.blocks.clear_blocks(cx);
                                this.blocks_bridge.sync_snapshot(
                                    this.blocks.blocks(),
                                    this.blocks.selected_block(),
                                );
                                if let Some(cb) = this.on_blocks_sync.clone() {
                                    cb(blocks::BlockSyncMsg::Clear, window, cx);
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_submit: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.submit_blocks_input(window, cx);
                            });
                        }
                    }),
                    on_history_nav: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |older, window, cx| {
                            ent.update(cx, |this, cx| {
                                this.navigate_blocks_history(older, window, cx);
                            });
                        }
                    }),
                    on_accept_completion: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.accept_blocks_completion(window, cx);
                            });
                        }
                    }),
                    on_confirm_and_run_completion: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.confirm_and_run_blocks_completion(window, cx);
                            });
                        }
                    }),
                    on_pick_completion: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |idx, window, cx| {
                            ent.update(cx, |this, cx| {
                                this.pick_blocks_completion(idx, window, cx);
                            });
                        }
                    }),
                    on_move_completion: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |delta, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.completion.move_selection(delta) {
                                    this.blocks.ensure_comp_selected_visible();
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_dismiss_completion: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.completion.dismiss();
                                cx.notify();
                            });
                        }
                    }),
                    on_select_adjacent_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |delta, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.select_adjacent_block(delta) {
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_toggle_selected_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            ent.update(cx, |this, cx| {
                                if let Some(id) = this.blocks.selected_block() {
                                    this.blocks.toggle_collapse(id);
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_rerun_selected_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            ent.update(cx, |this, cx| {
                                if let Some(id) = this.blocks.selected_block()
                                    && let Some(cmd) = this
                                        .blocks
                                        .blocks()
                                        .iter()
                                        .find(|b| b.id == id)
                                        .map(|b| b.command.clone())
                                {
                                    this.run_blocks_command(&cmd, cx);
                                }
                            });
                        }
                    }),
                    on_copy_selected_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            let selected = ent.read(cx).blocks.selected_block();
                            let text = selected.and_then(|id| {
                                let agent = ent.read(cx).blocks.agent_blocks.get(&id).cloned();
                                if let Some(a) = agent {
                                    return Some(a.read(cx).plain_transcript());
                                }
                                ent.read(cx)
                                    .blocks
                                    .blocks()
                                    .iter()
                                    .find(|b| b.id == id)
                                    .map(|b| b.plain_output())
                            });
                            if let Some(out) = text {
                                cx.write_to_clipboard(ClipboardItem::new_string(out));
                            }
                        }
                    }),
                    on_open_search: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                this.toggle_search(window, cx);
                            });
                        }
                    }),
                    on_toggle_agent_mode: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |window, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.agent_mode {
                                    this.exit_blocks_agent_mode(window, cx);
                                } else {
                                    this.blocks.enter_agent_mode();
                                    blocks::focus_blocks_input(&mut this.blocks, window, cx);
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_toggle_context_picker: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |_window, cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.context_picker_open = !this.blocks.context_picker_open;
                                if this.blocks.context_picker_open {
                                    this.blocks.model_combo_open = false;
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_set_context_filter: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |filter, cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.context_picker_filter = filter;
                                cx.notify();
                            });
                        }
                    }),
                    on_toggle_context_block: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |block_id, window, cx| {
                            ent.update(cx, |this, cx| {
                                let was_attached =
                                    this.blocks.agent_context_block_ids.contains(&block_id);
                                this.blocks.toggle_context_block(block_id);
                                if !was_attached && !this.blocks.agent_mode {
                                    this.blocks.enter_agent_mode();
                                    blocks::focus_blocks_input(&mut this.blocks, window, cx);
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_select_all_context_blocks: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |filter, cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.toggle_select_all_context_blocks(filter);
                                cx.notify();
                            });
                        }
                    }),
                    on_clear_context_blocks: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |filter, cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.clear_context_blocks_by_filter(filter);
                                cx.notify();
                            });
                        }
                    }),
                    on_toggle_model_combo: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |_window, cx| {
                            ent.update(cx, |this, cx| {
                                this.blocks.model_combo_open = !this.blocks.model_combo_open;
                                if this.blocks.model_combo_open {
                                    this.blocks.context_picker_open = false;
                                }
                                cx.notify();
                            });
                        }
                    }),
                    on_select_model: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |provider_id, model, _window, cx| {
                            let _ = crabport_core::config::update(|cfg| {
                                cfg.ai.active = provider_id;
                                cfg.ai.model = model;
                            });
                            ent.update(cx, |this, cx| {
                                this.blocks.model_combo_open = false;
                                cx.notify();
                            });
                        }
                    }),
                    on_stop_agent: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |cx| {
                            let active_agent = ent.read(cx).blocks.active_agent_block_id.and_then(
                                |id| ent.read(cx).blocks.agent_blocks.get(&id).cloned(),
                            );
                            if let Some(agent_ent) = active_agent {
                                agent_ent.update(cx, |v, cx| v.cancel_active_stream(cx));
                            }
                        }
                    }),
                    on_add_agent_files: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |paths, _window, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.agent_attached_files.add(paths) {
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_remove_agent_file: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |path, cx| {
                            ent.update(cx, |this, cx| {
                                if this.blocks.agent_attached_files.remove(&path) {
                                    cx.notify();
                                }
                            });
                        }
                    }),
                    on_pick_agent_files: Rc::new({
                        let ent = entity_for_blocks.clone();
                        move |_window, cx| {
                            let weak = ent.downgrade();
                            crate::views::panel::ai::pick_local_files(cx, move |paths, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    if this.blocks.agent_attached_files.add(paths) {
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    }),
                };

                // Initialize model search input & lazily fetch `/models` once
                // per configured provider whenever Agent controls are visible
                // (in Agent mode, after `/agent `, or context blocks attached).
                let show_agent_bar = self.blocks.agent_mode
                    || blocks::strip_agent_trigger(input_state.read(cx).value().as_ref()).is_some()
                    || !self.blocks.agent_context_block_ids.is_empty();
                if show_agent_bar {
                    blocks::ensure_blocks_model_search(&mut self.blocks, _window, cx);
                    let (cached_models, _) = crate::views::panel::ai::cached_model_catalog();
                    for (pid, models) in cached_models {
                        self.blocks.models_by_provider.entry(pid).or_insert(models);
                    }
                    let mut to_fetch: Vec<String> = Vec::new();
                    crabport_core::config::with(|cfg| {
                        for entry in &cfg.ai.providers {
                            if entry.base_url.trim().is_empty() {
                                continue;
                            }
                            let key = format!("{}|{}", entry.id, entry.base_url);
                            if self.blocks.model_fetch_attempts.insert(key)
                                && !self.blocks.models_by_provider.contains_key(&entry.id)
                            {
                                to_fetch.push(entry.id.clone());
                            }
                        }
                    });
                    if !to_fetch.is_empty() {
                        cx.defer_in(_window, move |this, _w, cx| {
                            for provider_id in to_fetch {
                                this.fetch_blocks_agent_models(provider_id, cx);
                            }
                        });
                    }
                }

                // If the searched block was evicted or cleared, close search.
                if self.search_visible
                    && let Some(target_id) = self.blocks_search_block_id
                    && !self.blocks.blocks().iter().any(|b| b.id == target_id)
                {
                    self.search_visible = false;
                    self.blocks_search_block_id = None;
                    self.blocks_search_matches.clear();
                    self.blocks_search_active = None;
                    self.blocks_search_filter = false;
                }

                if self.search_visible
                    && !self.search_query.is_empty()
                    && self.current_blocks_sig(cx) != self.blocks_search_sig
                {
                    self.recompute_matches(cx);
                }

                let active_hit = self
                    .blocks_search_active
                    .and_then(|idx| self.blocks_search_matches.get(idx))
                    .map(|h| (h.block_id, h.occ_in_block));
                let blocks_search = if self.search_visible {
                    blocks::BlocksSearchState {
                        target_block_id: self.blocks_search_block_id,
                        query: &self.search_query,
                        filter_only: self.blocks_search_filter,
                        active_hit,
                    }
                } else {
                    blocks::BlocksSearchState::default()
                };

                // Sync active search state into inline Agent blocks so Ctrl+F
                // highlights, filters, and reserves top spacing inside Agent
                // blocks just like Shell blocks.
                for (&bid, agent_ent) in &self.blocks.agent_blocks {
                    let is_target = self.search_visible && self.blocks_search_block_id == Some(bid);
                    let next_search = if is_target {
                        block_agent::AgentSearchState {
                            bar_open: true,
                            query: self.search_query.clone(),
                            filter_only: self.blocks_search_filter,
                            active_occ: active_hit.filter(|(b, _)| *b == bid).map(|(_, o)| o),
                        }
                    } else {
                        block_agent::AgentSearchState::default()
                    };
                    agent_ent.update(cx, |v, cx| v.set_search_state(next_search, cx));
                }

                // Keep the Blocks search bar mounted (with a stable ID per pane)
                // once `search_state` exists so closing smoothly animates its
                // height & opacity down to 0 instead of vanishing abruptly.
                let blocks_search_visible =
                    blocks_ui_active && self.search_visible && self.blocks_search_block_id.is_some();
                let blocks_search_bar = if blocks_ui_active
                    && let Some(state) = &self.search_state
                {
                    let ent_filter = entity_for_blocks.clone();
                    let ent_dir = entity_for_blocks.clone();
                    let ent_close = entity_for_blocks.clone();
                    let filter_toggle = Some(search::SearchFilterToggle {
                        active: self.blocks_search_filter,
                        tooltip: self.tooltip.clone(),
                        on_toggle: Rc::new(move |_w, cx| {
                            ent_filter.update(cx, |v, cx| v.toggle_blocks_search_filter(cx));
                        }),
                    });
                    Some(
                        search::render_search_bar(
                            format!("block-search-{}", self.count),
                            state,
                            blocks_search_visible,
                            self.blocks_search_active,
                            self.blocks_search_matches.len(),
                            filter_toggle,
                            move |dir, _w, cx| {
                                ent_dir.update(cx, |v, cx| v.advance_match(*dir, cx));
                            },
                            move |w, cx| {
                                ent_close.update(cx, |v, cx| v.close_search(w, cx));
                            },
                        )
                        .into_any_element(),
                    )
                } else {
                    None
                };

                let blocks_focused = input_state.read(cx).focus_handle(cx).is_focused(_window);
                let top_pad = px(self.blocks.sample_top_pad(_window));
                let pane_active = !self.multi_pane || self.pane_active;
                let detected_os = self.detected_os_id();
                let blocks_body = blocks::render_blocks_view(
                    self.count,
                    &mut self.blocks,
                    &input_state,
                    blocks_focused,
                    self.multi_pane,
                    pane_active,
                    self.multi_pane && self.pane_sync_input,
                    self.remote_host.is_empty(),
                    blocks_comp_enabled,
                    blocks_search,
                    blocks_search_bar,
                    blocks_presence.progress,
                    top_pad,
                    &cwd_label,
                    &host_label,
                    detected_os.as_deref(),
                    font_size,
                    self.tooltip.clone(),
                    callbacks,
                    _window,
                    cx,
                );

                // Always keep the Blocks view mounted inside the single stable
                // root container below (never swapping root containers at
                // `progress >= 0.999`) so enter/exit transitions never remount
                // children or replay inner animations.
                blocks_transition_overlay = Some(
                    div()
                        .absolute()
                        .inset_0()
                        .child(blocks_body)
                        .into_any_element(),
                );
            }
        }

        let blocks_settled = blocks_ui_active && blocks_presence.progress >= 0.999;

        // Transitioning out of Blocks UI (into Vim/ALT_SCREEN or toggling Blocks
        // Mode OFF): hand keyboard focus back to the native PTY canvas.
        if !blocks_ui_active && self.blocks_ui_was_active {
            self.blocks_ui_was_active = false;
            _window.focus(&focus_handle, cx);
        }

        div()
            .id(ElementId::Name(
                format!("terminal-view-{}", self.count).into(),
            ))
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(term_bg()))
            .track_focus(&focus_handle)
            .key_context(if self.session.alt_screen_active() {
                "CrabPortTerminal AltScreen"
            } else {
                "CrabPortTerminal"
            })
            .on_action(cx.listener(|this, _: &TerminalTab, _window, cx| {
                this.write_user_bytes(b"	", cx);
                this.session.scroll_to_bottom();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &TerminalShiftTab, _window, cx| {
                this.write_user_bytes(b"\x1b[Z", cx);
                this.session.scroll_to_bottom();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &TerminalIncreaseFont, _window, cx| {
                // Bump the persisted font size by 1px (clamped inside the
                // config accessor) and re-derive cell metrics. We go through
                // `config::update` so the change survives restarts and is
                // shared by every terminal tab in the app.
                let _ = crabport_core::config::update(|cfg| {
                    cfg.appearance.terminal.font_size =
                        (cfg.appearance.terminal.font_size + 1.0).clamp(8.0, 32.0);
                });
                this.reload_font_settings(cx);
            }))
            .on_action(cx.listener(|this, _: &TerminalDecreaseFont, _window, cx| {
                let _ = crabport_core::config::update(|cfg| {
                    cfg.appearance.terminal.font_size =
                        (cfg.appearance.terminal.font_size - 1.0).clamp(8.0, 32.0);
                });
                this.reload_font_settings(cx);
            }))
            .on_action(cx.listener(|this, _: &TerminalResetFont, _window, cx| {
                let _ = crabport_core::config::update(|cfg| {
                    cfg.appearance.terminal.font_size = 13.0;
                });
                this.reload_font_settings(cx);
            }))
            .on_action(
                cx.listener(|this, _: &crate::app::SplitVertical, _window, cx| {
                    if let Some(cb) = &this.on_split_request {
                        cb(crate::views::terminal::split::SplitDir::Vertical, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::app::SplitHorizontal, _window, cx| {
                    if let Some(cb) = &this.on_split_request {
                        cb(crate::views::terminal::split::SplitDir::Horizontal, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &crate::app::ClosePane, _window, cx| {
                if let Some(cb) = &this.on_close_request {
                    cb(cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &crate::app::TerminalSearch, window, cx| {
                    this.toggle_search(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                // While Blocks Mode UI is active, focus only lands on the root
                // terminal handle when the user has selected text inside a
                // Blocks output block — handle Cmd/Ctrl+C and Escape cleanly and
                // never leak keys to the hidden classic PTY underneath.
                let blocks_active_now = crabport_core::config::with(|cfg| {
                    cfg.appearance.terminal.block_mode
                }) && !this.session.alt_screen_active();
                if blocks_active_now {
                    let m = &event.keystroke.modifiers;
                    let is_copy = if cfg!(target_os = "macos") {
                        m.platform && !m.control && !m.alt && !m.shift
                    } else {
                        m.control && !m.platform && !m.alt && !m.shift
                    };
                    if is_copy && event.keystroke.key.as_str() == "c" {
                        if this.copy_blocks_output_selection(cx) {
                            cx.stop_propagation();
                        }
                    } else if !m.control
                        && !m.alt
                        && !m.platform
                        && !m.shift
                        && event.keystroke.key.as_str() == "escape"
                    {
                        if this.blocks.has_output_selection() {
                            this.blocks.clear_output_selection();
                            blocks::focus_blocks_input(&mut this.blocks, _window, cx);
                            cx.notify();
                            cx.stop_propagation();
                        } else if this.blocks.context_picker_open {
                            this.blocks.context_picker_open = false;
                            cx.notify();
                            cx.stop_propagation();
                        } else if this.blocks.model_combo_open {
                            this.blocks.model_combo_open = false;
                            cx.notify();
                            cx.stop_propagation();
                        } else if this.blocks.agent_mode {
                            this.exit_blocks_agent_mode(_window, cx);
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }
                    return;
                }
                // Kitty keyboard protocol: when active, every key is encoded as
                // `CSI u` (or its function-key escape) and routed straight to the
                // PTY, bypassing the IME text path. This is what lets TUI tools
                // such as opencode bind unambiguous keys and react to focus
                // changes. Falls back to the legacy path when the protocol is off.
                if this.session.kitty_keyboard_enabled() {
                    // macOS convention: leave ⌘ (platform) shortcuts to the
                    // app layer (copy/paste, scroll, search…). Only keys
                    // without ⌘ are encoded as `CSI u` — TUI tools bind
                    // ctrl/alt/shift combinations, not ⌘. This also keeps the
                    // app's copy/paste working while a kitty-aware TUI (e.g.
                    // opencode) is active.
                    if !event.keystroke.modifiers.platform {
                        if let Some(bytes) = encode_kitty_key(&event.keystroke) {
                            this.write_user_bytes(&bytes, cx);
                            this.session.scroll_to_bottom();
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                    }
                }
                // Key-repeat bypass for plain printable characters. macOS
                // swallows `isARepeat` keydowns for character keys by routing
                // them to the press-and-hold accent picker (gpui's
                // `apple_press_and_hold_enabled` defaults to true and
                // ElementInputHandler in gpui 0.2 offers no override), so
                // holding a key (e.g. `D` in vim normal mode) would only fire
                // once. When no IME composition is active, write the repeated
                // character straight to the PTY here — the same thing the
                // platform would do via insertText:, minus the swallow.
                // Composition keys still fall through to the IME path below.
                let composing = this
                    .marked_text
                    .lock()
                    .as_ref()
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                let m = &event.keystroke.modifiers;
                if !composing
                    && event.is_held
                    && !m.control
                    && !m.alt
                    && !m.platform
                    && !m.function
                    && let Some(ch) = event.keystroke.key_char.as_deref()
                    && !ch.is_empty()
                {
                    this.write_user_bytes(ch.as_bytes(), cx);
                    this.session.scroll_to_bottom();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                match Self::resolve_keystroke(&event.keystroke, &this.bindings) {
                    Some(KeyAction::Action(TerminalAction::Copy)) => {
                        this.pending_copy = true;
                        cx.notify();
                    }
                    Some(KeyAction::Action(TerminalAction::Paste)) => {
                        this.pending_paste = true;
                        cx.notify();
                    }
                    Some(KeyAction::Action(TerminalAction::Search)) => {
                        this.toggle_search(_window, cx);
                    }
                    Some(KeyAction::Bytes(bytes)) => {
                        // While the IME is actively composing (preedit text
                        // is non-empty), editing keys — Backspace / Delete —
                        // must reach the platform's input context so it can
                        // edit the in-progress composition (e.g. delete a
                        // pinyin letter in the candidate window). If we wrote
                        // the raw control byte to the PTY and called
                        // `stop_propagation`, the IME would never see the
                        // key and the Backspace would silently leak into the
                        // terminal as a DEL (#58). So: when preedit is active
                        // AND the matched byte is an editing key, fall through
                        // to the platform instead of writing.
                        let is_editing_key = matches!(
                            bytes.as_slice(),
                            [0x08] | [0x7f] | [0x1b] | [b'\r'] | [0x1b, b'[', b'3', b'~']
                        );
                        let composing = this
                            .marked_text
                            .lock()
                            .as_ref()
                            .map(|s| !s.is_empty())
                            .unwrap_or(false);
                        if composing && is_editing_key {
                            return;
                        }
                        this.write_user_bytes(&bytes, cx);
                        this.session.scroll_to_bottom();
                        cx.notify();
                        // Stop propagation so the platform's IME input context
                        // doesn't also receive this keydown. These Bytes come
                        // from keybind matches (Enter, Tab, Backspace, arrows,
                        // Ctrl-sequences) — i.e. control sequences, not text —
                        // and we don't want the IME to swallow or echo them.
                        cx.stop_propagation();
                    }
                    None => {
                        // Keys with Ctrl held that no binding covers fall
                        // through to the xterm control-byte table (#88):
                        // Keys no binding covers fall through to the xterm
                        // encodings:
                        //
                        // - `Ctrl+<char>` → its control byte (#88). gpui
                        //   leaves `key_char` unset whenever Ctrl is held, and
                        //   reports the shifted character as the key name with
                        //   `shift` cleared, so `Ctrl+Shift+-` arrives as
                        //   `key = "_"` — a name no binding matched, and the
                        //   IME path never sees control keydowns either.
                        // - Special keys (arrows, Home/End, PageUp/PageDown,
                        //   Insert/Delete, F1–F12) → the xterm forms that
                        //   follow the program's DECCKM mode and carry
                        //   modifiers, which is what vim/less need.
                        //
                        // Skipped while an IME composition is active so
                        // editing keys still reach the input context.
                        let composing = this
                            .marked_text
                            .lock()
                            .as_ref()
                            .map(|s| !s.is_empty())
                            .unwrap_or(false);
                        if !composing {
                            // Encode Alt+<key> / Ctrl+Alt+<key> as ESC-prefixed
                            // Meta sequences so Vim/Neovim `<M-...>` and
                            // `<C-M-...>` shortcuts work. On macOS, restrict
                            // Option-as-Meta to alternate-screen TUIs so Option
                            // still types accented characters in plain shells.
                            let allow_alt_meta =
                                !cfg!(target_os = "macos") || this.session.alt_screen_active();
                            let bytes = keybind::control_byte(&event.keystroke)
                                .map(|byte| vec![byte])
                                .or_else(|| {
                                    if allow_alt_meta {
                                        keybind::encode_alt_key(&event.keystroke)
                                    } else {
                                        None
                                    }
                                })
                                .or_else(|| {
                                    keybind::encode_special_key(
                                        &event.keystroke.key,
                                        &event.keystroke.modifiers,
                                        this.session.app_cursor_mode(),
                                    )
                                });
                            if let Some(bytes) = bytes {
                                this.write_user_bytes(&bytes, cx);
                                this.session.scroll_to_bottom();
                                cx.notify();
                                // Stop propagation so the platform's IME input
                                // context doesn't also receive this keydown:
                                // these are control sequences, not text.
                                cx.stop_propagation();
                            }
                        }
                    }
                }
            }))
            .child(if blocks_settled {
                // Settled fully inside Blocks Mode: keep the PTY grid dimensions
                // synced without spending frame time shaping/painting classic
                // terminal glyphs underneath.
                canvas(
                    move |bounds, window, _cx| {
                        let _ = sync_pty_grid(
                            bounds,
                            cell_width,
                            line_height,
                            &last_resized_grid,
                            &session,
                            &selection_prepaint,
                            window,
                            view_id,
                        );
                        *last_bounds.lock() = Some(bounds);
                    },
                    |_bounds, _state, _window, _cx| {},
                )
                .absolute()
                .inset_0()
                .into_any_element()
            } else {
                div()
                    .size_full()
                    .pt_2()
                    .pl_2()
                    .relative()
                    .child(
                canvas(
                    // ---- prepaint: resize + try-lock incremental snapshot ----
                    move |bounds, window, _cx| {
                        let mut last = last_bounds.lock();
                        // Keep the PTY grid in sync with the current bounds
                        // (see `sync_pty_grid` for why we resize eagerly).
                        let resized = sync_pty_grid(
                            bounds,
                            cell_width,
                            line_height,
                            &last_resized_grid,
                            &session,
                            &selection_prepaint,
                            window,
                            view_id,
                        );

                        *last = Some(bounds);

                        let pal = palette();

                        // Try to update the snapshot without stalling. If the
                        // reader holds the lock, reuse last frame's snapshot.
                        let got = session.try_with_term_mut(|term| {
                            let mut cache = render_cache.lock();

                            let grid_cols = term.grid().columns();
                            let grid_lines = term.grid().screen_lines();
                            let offset = term.grid().display_offset();

                            if resized || cache.cols != grid_cols || cache.rows_count != grid_lines
                            {
                                cache.resize(grid_cols, grid_lines);
                            }

                            // Collect dirty rows from alacritty damage.
                            let mut full = false;
                            let mut dirty_rows: Vec<usize> = Vec::new();
                            match term.damage() {
                                TermDamage::Full => full = true,
                                TermDamage::Partial(iter) => {
                                    for ld in iter {
                                        if ld.line < grid_lines {
                                            dirty_rows.push(ld.line);
                                        }
                                    }
                                }
                            }
                            term.reset_damage();

                            let grid = term.grid();
                            let update_row = |row: usize, cache: &mut RenderCache| {
                                let li =
                                    alacritty_terminal::index::Line(row as i32 - offset as i32);
                                let mut cells = Vec::with_capacity(grid_cols);
                                let mut has_bg = false;
                                for col in 0..grid_cols {
                                    let cell = &grid[li][alacritty_terminal::index::Column(col)];
                                    let custom_bg = cell.bg != Color::Named(NamedColor::Background);
                                    if custom_bg || cell.flags.contains(Flags::INVERSE) {
                                        has_bg = true;
                                    }
                                    cells.push(CellSnap {
                                        c: cell.c,
                                        fg: ansi_color_to_rgb(&cell.fg, pal),
                                        bg: ansi_color_to_rgb(&cell.bg, pal),
                                        flags: cell.flags,
                                        custom_bg,
                                    });
                                }
                                let h = hash_row(&cells);
                                cache.rows[row] = RowSnapshot {
                                    cells,
                                    hash: h,
                                    has_bg,
                                };
                            };

                            if full {
                                for row in 0..grid_lines {
                                    update_row(row, &mut cache);
                                }
                            } else {
                                for &row in &dirty_rows {
                                    update_row(row, &mut cache);
                                }
                            }

                            // Skip the expensive renderable_content() call; we
                            // only need cursor point + shape for rendering.
                            let cursor_point = term.grid().cursor.point;
                            let cursor_shape = term.cursor_style().shape;
                            let history_size = grid.history_size() as i32;
                            // Persist offset for mouse handlers.
                            display_offset_atomic.store(offset as i32, Ordering::Relaxed);
                            history_size_atomic.store(history_size, Ordering::Relaxed);
                            visible_rows_atomic.store(grid_lines as i32, Ordering::Relaxed);
                            (
                                Some((cursor_point, cursor_shape)),
                                grid_cols,
                                grid_lines,
                                offset as i32,
                                history_size,
                            )
                        });

                        match got {
                            Some(v) => v,
                            None => {
                                let cache = render_cache.lock();
                                (None, cache.cols, cache.rows_count, 0, 0)
                            }
                        }
                    },
                    // ---- paint: hash-keyed LRU shaped lines ----
                    move |bounds, lines, window, cx| {
                        let (cursor, num_cols, _num_lines, display_offset, _history_size) = lines;
                        // cursor is Option<(Point, CursorShape)>

                        // Keep the PTY grid in sync with the *current* paint
                        // bounds on every frame. The frame pump drives repaints
                        // through `cx.notify()` without re-running layout, so the
                        // prepaint-time resize alone would miss any size change
                        // that happened without a relayout — e.g. the canvas
                        // bounds spontaneously shrinking (or a detached/split
                        // layout) would lock the grid at the wrong size. By
                        // resizing here we self-correct every painted frame.
                        sync_pty_grid(
                            bounds,
                            cell_width,
                            line_height,
                            &last_resized_grid_paint,
                            &session_paint,
                            &selection_paint_resize,
                            window,
                            view_id,
                        );

                        let text_system = window.text_system().clone();

                        let sel_guard = selection.lock();
                        let sel: Option<Selection> = sel_guard.clone();
                        drop(sel_guard);

                        let mut cache = render_cache_paint.lock();

                        // Single viewport-wide background fill.
                        window.paint_quad(fill(
                            Bounds::new(bounds.origin, bounds.size),
                            rgb(term_bg()),
                        ));

                        let row_count = cache.rows_count;

                        // Search highlights bucketed by viewport row, built
                        // once per frame. Scanning the whole match list inside
                        // the per-row loop made painting O(rows × matches) —
                        // with a common search term on a scrolled-back
                        // terminal that is tens of thousands of comparisons
                        // every frame. Each match row is now visited exactly
                        // once. Empty when no search is active, so the
                        // non-search path allocates nothing.
                        let search_rects_by_row: Vec<Vec<(usize, usize, Hsla)>> =
                            if search_matches_paint.is_empty() {
                                Vec::new()
                            } else {
                                let mut by_row: Vec<Vec<(usize, usize, Hsla)>> =
                                    vec![Vec::new(); row_count];
                                for (mi, m) in search_matches_paint.iter().enumerate() {
                                    let color = search_match_color(Some(mi) == search_active_paint);
                                    let single_row = m.start_line == m.end_line;
                                    // Grid line → viewport row.
                                    let vp_start = m.start_line + display_offset;
                                    let vp_end = m.end_line + display_offset;
                                    if vp_end < 0 || vp_start > row_count as i32 - 1 {
                                        continue;
                                    }
                                    let first = vp_start.max(0) as usize;
                                    let last = vp_end.min(row_count as i32 - 1).max(0) as usize;
                                    for (vp_row, rects) in by_row
                                        .iter_mut()
                                        .enumerate()
                                        .skip(first)
                                        .take(last - first + 1)
                                    {
                                        let (lo, hi) = if single_row {
                                            let lo = m.start_col.min(num_cols);
                                            let hi = (m.end_col + 1).min(num_cols).max(lo + 1);
                                            (lo, hi)
                                        } else if vp_row as i32 == vp_start {
                                            (m.start_col.min(num_cols), num_cols)
                                        } else if vp_row as i32 == vp_end {
                                            (0, (m.end_col + 1).min(num_cols))
                                        } else {
                                            (0, num_cols)
                                        };
                                        if hi > lo {
                                            rects.push((lo, hi - lo, color));
                                        }
                                    }
                                }
                                by_row
                            };

                        for row_idx in 0..row_count {
                            let y = bounds.origin.y + line_height * row_idx as f32;

                            // Convert selection grid lines to viewport rows.
                            // viewport_row = grid_line + display_offset
                            //
                            // `is_empty()` hides the highlight for a clicked-but-
                            // not-yet-dragged single cell so a plain click
                            // doesn't visually select anything.
                            let (sel_start, sel_end) =
                                if let Some(ref s) = sel.as_ref().filter(|s| !s.is_empty()) {
                                    let (sr, er, sc, ec) = s.range();
                                    let vp_sr = sr + display_offset;
                                    let vp_er = er + display_offset;
                                    let ri = row_idx as i32;
                                    if ri < vp_sr || ri > vp_er {
                                        (None, None)
                                    } else if vp_sr == vp_er {
                                        let lo = sc.min(num_cols);
                                        let hi = (ec + 1).min(num_cols).max(lo + 1);
                                        (Some(lo), Some(hi))
                                    } else if ri == vp_sr {
                                        let col = if s.start_row <= s.end_row {
                                            s.start_col
                                        } else {
                                            s.end_col
                                        };
                                        (Some(col.min(num_cols)), Some(num_cols))
                                    } else if ri == vp_er {
                                        let col = if s.start_row <= s.end_row {
                                            s.end_col
                                        } else {
                                            s.start_col
                                        };
                                        (Some(0), Some(col.saturating_add(1).min(num_cols)))
                                    } else {
                                        (Some(0), Some(num_cols))
                                    }
                                } else {
                                    (None, None)
                                };

                            let row_selected = sel_start.is_some();
                            let row = &cache.rows[row_idx];

                            // Background layer: only if the row needs it.
                            if row.has_bg || row_selected {
                                let mut rects: Vec<(usize, usize, Hsla)> = Vec::new();
                                for (ci, cell) in row.cells.iter().enumerate() {
                                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                                        continue;
                                    }
                                    let is_sel = sel_start
                                        .is_some_and(|ss| ci >= ss && ci < sel_end.unwrap_or(0));
                                    let is_inv = cell.flags.contains(Flags::INVERSE);
                                    let wide = cell.flags.contains(Flags::WIDE_CHAR);

                                    let is_dim = cell.flags.contains(Flags::DIM);
                                    let bg_color: Option<Hsla> = if is_sel {
                                        Some(rgb(selection_bg()).into())
                                    } else if is_inv {
                                        Some(
                                            rgb(if is_dim { dim_color(cell.fg) } else { cell.fg })
                                                .into(),
                                        )
                                    } else if cell.custom_bg {
                                        Some(rgb(cell.bg).into())
                                    } else {
                                        None
                                    };

                                    if let Some(color) = bg_color {
                                        let n = if wide { 2 } else { 1 };
                                        if let Some(last) = rects.last_mut() {
                                            if last.0 + last.1 == ci && last.2 == color {
                                                last.1 += n;
                                                continue;
                                            }
                                        }
                                        rects.push((ci, n, color));
                                    }
                                }
                                for (col, n, color) in rects {
                                    let cell_x = bounds.origin.x + col as f32 * cell_width;
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            point(cell_x, y),
                                            size(cell_width * n as f32, line_height),
                                        ),
                                        color,
                                    ));
                                }
                            }

                            // Search match highlights. Drawn after the cell
                            // background layer but before the text so the text
                            // remains visible on top of the match highlight.
                            // The rects were bucketed by viewport row once
                            // before this loop, so each row only visits its
                            // own matches.
                            //
                            // The active match gets a brighter highlight so
                            // the user can see which one they're on.
                            if let Some(search_rects) = search_rects_by_row.get(row_idx) {
                                for &(col, n, color) in search_rects {
                                    if n == 0 {
                                        continue;
                                    }
                                    let cell_x = bounds.origin.x + col as f32 * cell_width;
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            point(cell_x, y),
                                            size(cell_width * n as f32, line_height),
                                        ),
                                        color,
                                    ));
                                }
                            }

                            // Text layer: hash-keyed LRU; reshape only on miss.
                            //
                            // We pass `force_width = Some(cell_width)` so every
                            // glyph is laid out on a strict monospace grid
                            // where glyph N sits at x = N * cell_width. This is
                            // essential for CJK characters: alacritty gives a
                            // wide char two grid columns + a WIDE_CHAR_SPACER
                            // (so the cell grid treats it as 2 cells wide),
                            // but the underlying font's natural advance for
                            // that glyph is typically ~1.7-1.8x the ASCII
                            // advance rather than exactly 2x. Without forcing,
                            // the shaped line's natural width drifts relative
                            // to the cell grid, so backgrounds, the cursor,
                            // selection rects, and following glyphs all end up
                            // misaligned by a growing offset. `force_width`
                            // repositions each glyph to its grid slot based on
                            // its index in the shaped run, so a wide CJK char
                            // (1 glyph spanning 2 cells) lands exactly at
                            // 2 * cell_width. ASCII chars (1 glyph = 1 cell)
                            // are unaffected since their natural advance is
                            // already cell_width.
                            let hash = row.hash;
                            if cache.shaped.peek(&hash).is_none() {
                                let (line_text, runs) =
                                    build_runs(&cache.rows[row_idx].cells, num_cols);
                                if !line_text.is_empty() && !runs.is_empty() {
                                    let shaped = text_system.shape_line(
                                        line_text.into(),
                                        font_size,
                                        &runs,
                                        Some(cell_width),
                                    );
                                    cache.shaped.put(hash, shaped);
                                }
                            }
                            if let Some(shaped) = cache.shaped.get(&hash) {
                                let _ = shaped.paint(
                                    point(bounds.origin.x, y),
                                    line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        }

                        drop(cache);

                        // Cursor (no reshape involved).
                        // cursor.point.line is a grid line; convert to viewport row.
                        if let Some((cursor_point, cursor_shape)) = cursor
                            && cursor_shape != CursorShape::Hidden
                        {
                            let cursor_vp_row = cursor_point.line.0 + display_offset;
                            if cursor_vp_row >= 0 && cursor_vp_row < row_count as i32 {
                                let cx_x =
                                    bounds.origin.x + cursor_point.column.0 as f32 * cell_width;
                                let cx_y = bounds.origin.y + cursor_vp_row as f32 * line_height;
                                // Cache the cursor's window-space bounds so the
                                // IME input handler can position the candidate
                                // window there via `bounds_for_range`.
                                *cursor_bounds_paint.lock() =
                                    Bounds::new(point(cx_x, cx_y), size(cell_width, line_height));
                                // Focused → solid cursor; not focused → hollow
                                // outline (no blinking).
                                let focused = is_focused_paint.load(Ordering::Acquire);
                                paint_cursor(
                                    cursor_shape,
                                    cx_x,
                                    cx_y,
                                    cell_width,
                                    line_height,
                                    focused,
                                    window,
                                );
                            }
                        }

                        // Render IME preedit (marked) text inline at the cursor
                        // so the user sees live composition feedback while typing
                        // Chinese/Japanese/Korean. The text is drawn at the
                        // terminal cursor position with a subtle underline so it
                        // reads as in-progress input rather than committed text.
                        let marked = marked_text_paint.lock().clone();
                        if let Some(text) = marked
                            && !text.is_empty()
                        {
                            let cb = *cursor_bounds_paint.lock();
                            let preedit_run = crate::views::terminal::runs::make_run(
                                text.len(),
                                false,
                                false,
                                term_fg(),
                                false,
                                0,
                                true,
                            );
                            let runs = vec![preedit_run];
                            let shaped =
                                text_system.shape_line(text.clone().into(), font_size, &runs, None);
                            let _ = shaped.paint(
                                point(cb.origin.x, cb.origin.y),
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        }

                        // Register the IME input handler so the platform routes
                        // composition events (Chinese/Japanese/Korean input) to
                        // this terminal view. `handle_input` is a no-op when the
                        // view is not focused, so this is safe to call every frame.
                        window.handle_input(
                            &focus_handle_input,
                            gpui::ElementInputHandler::new(bounds, entity_input.clone()),
                            cx,
                        );

                        // Scrollbar is rendered as an interactive overlay div outside
                        // the canvas; nothing to paint here.
                    },
                )
                .size_full(),
            )
            // Transparent overlay div for mouse events (selection + scroll).
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_scroll({
                        let session = session_c.clone();
                        let needs_repaint = needs_repaint.clone();
                        let entity = entity.clone();
                        let line_height = line_height;
                        let cell_width = cell_width;
                        let last_bounds = last_bounds_c.clone();
                        let display_offset_mouse = display_offset_mouse.clone();
                        move |event, _window, cx| {
                            let delta = event.delta.pixel_delta(line_height);
                            let dy = delta.y / line_height;
                            if dy.abs() < 0.001 {
                                return;
                            }
                            // Shift bypasses alt-screen / mouse-mode
                            // forwarding so the user can reach the
                            // scrollback buffer even inside vim / less.
                            let shift = event.modifiers.shift;
                            // Compute the pointer's grid cell for
                            // mouse-mode wheel reports. Fall back to
                            // (0, 0) if the bounds aren't known yet or
                            // the pointer is outside the grid.
                            let cell = if shift {
                                (0, 0)
                            } else if let Some(bounds) = *last_bounds.lock() {
                                let offset = display_offset_mouse.load(Ordering::Relaxed);
                                mouse_to_grid(
                                    event.position,
                                    bounds,
                                    cell_width,
                                    line_height,
                                    offset,
                                )
                                .map(|(c, r)| (c, r.max(0) as usize))
                                .unwrap_or((0, 0))
                            } else {
                                (0, 0)
                            };
                            let _ = entity.update(cx, |this, _cx| {
                                this.scroll_accumulator += dy;
                                let lines = this.scroll_accumulator.trunc() as i32;
                                if lines != 0 {
                                    this.scroll_accumulator -= lines as f32;
                                    session.handle_wheel(lines, cell, shift);
                                }
                            });
                            // Notify immediately for low-latency scroll feedback;
                            // the frame pump coalesces subsequent PTY-driven repaints.
                            needs_repaint.store(true, Ordering::Release);
                            let _ = entity.update(cx, |_, cx| cx.notify());
                        }
                    })
                    .on_mouse_down(MouseButton::Left, {
                        let selection = selection_c.clone();
                        let last_bounds = last_bounds_c.clone();
                        let needs_repaint = needs_repaint.clone();
                        let cell_width = cell_width;
                        let line_height = line_height;
                        let display_offset_mouse = display_offset_mouse.clone();
                        let session_for_dblclick = session_c.clone();
                        let session_for_mouse = session_c.clone();
                        move |event, _window, _cx| {
                            // Scrollbar strip guard — runs BEFORE the
                            // mouse-mode report so a click on the scrollbar
                            // neither starts a local selection nor gets
                            // forwarded to the PTY as a grid-located press.
                            // Without this, a TUI in mouse-reporting mode
                            // (vim / less / htop) would receive a phantom
                            // "press at column 50" when the user just meant
                            // to drag the scrollbar, and the press would
                            // never be paired with a release (we also early
                            // return on `on_mouse_up` for the same strip).
                            // Scrollbar::WIDTH is private, so we hardcode the
                            // gpui-component value
                            // (THUMB_ACTIVE_INSET*2 + THUMB_ACTIVE_WIDTH).
                            let in_scrollbar = match *last_bounds.lock() {
                                Some(bounds) => {
                                    event.position.x
                                        > bounds.origin.x + bounds.size.width - px(16.0)
                                }
                                None => false,
                            };
                            if in_scrollbar {
                                return;
                            }
                            // If the program is in mouse-reporting mode and
                            // Shift is NOT held, forward the click to the PTY
                            // instead of doing a local text selection. This is
                            // what lets TUI tools (e.g. opencode) handle clicks.
                            if !event.modifiers.shift {
                                if let Some(bounds) = *last_bounds.lock() {
                                    let offset = display_offset_mouse.load(Ordering::Relaxed);
                                    if let Some((col, row)) = mouse_to_grid(
                                        event.position,
                                        bounds,
                                        cell_width,
                                        line_height,
                                        offset,
                                    ) {
                                        if session_for_mouse.report_mouse_button(
                                            0,
                                            (col as usize, row as usize),
                                            true,
                                            false,
                                        ) {
                                            return;
                                        }
                                    }
                                }
                            }
                            if let Some(bounds) = *last_bounds.lock() {
                                let offset = display_offset_mouse.load(Ordering::Relaxed);
                                if let Some((col, row)) = mouse_to_grid(
                                    event.position,
                                    bounds,
                                    cell_width,
                                    line_height,
                                    offset,
                                ) {
                                    // Double-click selects the word at the click
                                    // position; triple-click selects the whole line.
                                    // Single click starts a normal drag selection.
                                    let new_sel = if event.click_count >= 3 {
                                        Some(select_line(
                                            session_for_dblclick
                                                .with_term(|term| term.grid().columns()),
                                            row,
                                        ))
                                    } else if event.click_count == 2 {
                                        session_for_dblclick.with_term(|term| {
                                            let grid = term.grid();
                                            select_word(grid, grid.columns(), col, row)
                                        })
                                    } else {
                                        Some(Selection::new(col, row))
                                    };
                                    if let Some(sel) = new_sel {
                                        *selection.lock() = Some(sel);
                                    }
                                    needs_repaint.store(true, Ordering::Release);
                                }
                            }
                        }
                    })
                    .on_mouse_move({
                        let selection = selection_c.clone();
                        let last_bounds = last_bounds_c.clone();
                        let needs_repaint = needs_repaint.clone();
                        let cell_width = cell_width;
                        let line_height = line_height;
                        let display_offset_mouse_move = display_offset_mouse_move.clone();
                        let session_for_mouse_move = session_c.clone();
                        move |event, _window, _cx| {
                            if event.dragging() {
                                // Forward drag motions to the PTY in mouse mode
                                // (Shift bypasses to allow local selection).
                                if !event.modifiers.shift {
                                    if let Some(bounds) = *last_bounds.lock() {
                                        let offset =
                                            display_offset_mouse_move.load(Ordering::Relaxed);
                                        if let Some((col, row)) = mouse_to_grid(
                                            event.position,
                                            bounds,
                                            cell_width,
                                            line_height,
                                            offset,
                                        ) {
                                            if session_for_mouse_move.report_mouse_button(
                                                0,
                                                (col as usize, row as usize),
                                                true,
                                                true,
                                            ) {
                                                return;
                                            }
                                        }
                                    }
                                }
                                if let Some(bounds) = *last_bounds.lock() {
                                    let offset = display_offset_mouse_move.load(Ordering::Relaxed);
                                    if let Some((col, row)) = mouse_to_grid(
                                        event.position,
                                        bounds,
                                        cell_width,
                                        line_height,
                                        offset,
                                    ) {
                                        // Only extend an in-progress drag selection.
                                        // Word/line selections from double/triple click
                                        // have `active == false` and should not be
                                        // mutated by a subsequent drag — otherwise
                                        // dragging after a double-click would
                                        // collapse the word selection back to a
                                        // single cell.
                                        if let Some(ref mut sel) = *selection.lock() {
                                            if !sel.active {
                                                return;
                                            }
                                            sel.end_col = col;
                                            sel.end_row = row;
                                            needs_repaint.store(true, Ordering::Release);
                                        }
                                    }
                                }
                            }
                        }
                    })
                    .on_mouse_up(MouseButton::Left, {
                        let selection = selection_c.clone();
                        let last_bounds = last_bounds_c.clone();
                        let needs_repaint = needs_repaint.clone();
                        let cell_width = cell_width;
                        let line_height = line_height;
                        let display_offset_mouse_up = display_offset_mouse_up.clone();
                        let session_for_mouse_up = session_c.clone();
                        move |event, _window, cx| {
                            // Scrollbar strip guard — symmetric with the
                            // `on_mouse_down` guard above. A release on the
                            // scrollbar strip must NOT be forwarded to the
                            // PTY as a grid-located release (a stray release
                            // without a matching in-grid press confuses TUIs
                            // in mouse mode), must NOT finalize a selection
                            // whose end column would be `mouse_to_grid`'s
                            // 999-clamp nonsense, and must NOT auto-copy that
                            // nonsense span into the clipboard. We just bail.
                            let in_scrollbar = match *last_bounds.lock() {
                                Some(bounds) => {
                                    event.position.x
                                        > bounds.origin.x + bounds.size.width - px(16.0)
                                }
                                None => false,
                            };
                            if in_scrollbar {
                                return;
                            }
                            // If the press started a mouse-mode drag, just send
                            // the release to the PTY; skip local selection logic.
                            if !event.modifiers.shift {
                                if let Some(bounds) = *last_bounds.lock() {
                                    let offset = display_offset_mouse_up.load(Ordering::Relaxed);
                                    if let Some((up_col, up_row)) = mouse_to_grid(
                                        event.position,
                                        bounds,
                                        cell_width,
                                        line_height,
                                        offset,
                                    ) {
                                        if session_for_mouse_up.report_mouse_button(
                                            0,
                                            (up_col as usize, up_row as usize),
                                            false,
                                            false,
                                        ) {
                                            return;
                                        }
                                    }
                                }
                            }
                            if let Some(bounds) = *last_bounds.lock() {
                                let offset = display_offset_mouse_up.load(Ordering::Relaxed);
                                if let Some((up_col, up_row)) = mouse_to_grid(
                                    event.position,
                                    bounds,
                                    cell_width,
                                    line_height,
                                    offset,
                                ) {
                                    let sel_guard = selection.lock();
                                    // Only apply the "click without drag → clear"
                                    // logic to in-progress drag selections
                                    // (`active == true`). Word/line selections
                                    // from double/triple click have
                                    // `active == false` and must survive the
                                    // mouse-up even when start == up (e.g.
                                    // double-clicking a single-character word).
                                    let clear = if let Some(ref sel) = *sel_guard {
                                        sel.active
                                            && sel.start_col == up_col
                                            && sel.start_row == up_row
                                    } else {
                                        false
                                    };
                                    drop(sel_guard);
                                    if clear {
                                        *selection.lock() = None;
                                    } else if let Some(ref mut sel) = *selection.lock() {
                                        sel.active = false;
                                    }
                                }
                            }

                            // Auto-copy on select: once the user finishes a
                            // drag / double / triple click that yields a real
                            // selection, copy the selected text to the
                            // clipboard (no explicit Copy action needed).
                            // Single clicks clear the selection above, so the
                            // re-lock below sees `None` and leaves the
                            // clipboard untouched. We deliberately do *not*
                            // fall back to the whole visible grid (unlike the
                            // explicit Copy shortcut) — auto-copy is strictly
                            // "what was highlighted." The brief selection
                            // clone is dropped before we touch the term lock
                            // or the system clipboard so we never hold the
                            // two locks at once.
                            let sel_to_copy = {
                                let sel_guard = selection.lock();
                                match *sel_guard {
                                    Some(ref sel) if !sel.is_empty() => Some(sel.clone()),
                                    _ => None,
                                }
                            };
                            if let Some(sel) = sel_to_copy {
                                let text =
                                    TerminalView::copy_selected_text(&session_for_mouse_up, &sel);
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }

                            needs_repaint.store(true, Ordering::Release);
                        }
                    })
                    .on_mouse_down(MouseButton::Right, {
                        let on_context_menu = on_context_menu.clone();
                        move |event, _window, cx| {
                            // Right-click inside the terminal pane: surface a
                            // Copy/Paste/Select-All context menu via the
                            // app-injected callback. The app owns the
                            // `ContextMenuController` and decides which items
                            // to show; the terminal view just reports the
                            // click position + pane id.
                            if let Some(cb) = &on_context_menu {
                                cb(pane_id_for_ctx, event.position, cx);
                            }
                        }
                    }),
                )
                .into_any_element()
            })
            // Scrollbar overlay: only visible when there is scrollback history
            // and the classic PTY canvas is visible.
            .when(!blocks_settled && history_size_sb.load(Ordering::Relaxed) > 0, |el| {
                // Keep the handle's line_height fresh so its `offset()` /
                // `content_size()` math agrees with the latest font metrics.
                scrollbar_handle.set_line_height(line_height);
                el.child(
                    crate::components::scroll::ScrollbarOverlay::vertical(
                        "terminal-scrollbar-overlay",
                        scrollbar_handle.clone(),
                    )
                    .smooth(false),
                )
            })
            // Mid-transition Blocks enter/exit cross-fade overlay.
            .when_some(blocks_transition_overlay, |el, overlay| el.child(overlay))
            // Per-pane floating search bar for classic terminal mode (renders
            // inside this pane in both single-pane and multi-pane layouts; in
            // Blocks mode the search bar renders inline inside the target block).
            .when_some(
                (!blocks_ui_active)
                    .then(|| self.search_state.clone())
                    .flatten(),
                |el, state| {
                    let ent_dir = cx.entity();
                    let ent_close = cx.entity();
                    let pane_search_visible = self.search_visible;
                    let pane_search_active = self.search_active;
                    let pane_search_total = self.search_matches.len();
                    let search_prefix = format!("pane-search-{}", self.count);
                    el.child(
                        div()
                            .absolute()
                            .top_2()
                            .right_2()
                            .flex()
                            .flex_col()
                            .items_end()
                            .when(pane_search_visible, |d| d.occlude())
                            .child(search::render_search_bar(
                                search_prefix,
                                &state,
                                pane_search_visible,
                                pane_search_active,
                                pane_search_total,
                                None,
                                move |dir, _w, cx| {
                                    ent_dir.update(cx, |v, cx| v.advance_match(*dir, cx));
                                },
                                move |w, cx| {
                                    ent_close.update(cx, |v, cx| v.close_search(w, cx));
                                },
                            )),
                    )
                },
            )
            // Connection overlay — shown for remote sessions (SSH / Telnet)
            // and during the local-PTY startup window, while
            // `PendingPtyBackend` is constructing the real `PtyBackend` on a
            // background thread. Once the local PTY is ready the overlay
            // fades out via `update_status(RemoteStatus::Local, ...)`.
            //
            // Note: the host-key confirmation prompt is no longer rendered
            // here. It is surfaced via the global `AlertController` (held by
            // `CrabportApp`), which `render_content` triggers when it sees a
            // pending host key on the active terminal view. That way the
            // dialog overlays the whole window and is unaffected by the
            // terminal container's padding.
            .when(is_remote || overlay_visible, |el| {
                let on_reconnect: Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)> =
                    Rc::new(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.reconnect(cx);
                    }));
                el.child(render_connection_overlay(
                    overlay_visible,
                    is_fading_out,
                    current_status,
                    &log_entries,
                    self.count,
                    spinner_rotation_mrad,
                    Some(on_reconnect),
                ))
            })
            .into_any_element()
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if crabport_core::config::with(|cfg| cfg.appearance.terminal.block_mode)
            && !self.session.alt_screen_active()
            && let Some(ref input) = self.blocks.input_state
        {
            return input.read(cx).focus_handle(cx);
        }
        self.focus_handle.clone()
    }
}

impl CrabPortTab for TerminalView {
    fn close(&mut self) {
        self.session.close();
    }
}

/// IME / text input integration.
///
/// The terminal is modeled as a virtual document whose only content is the
/// current IME preedit (marked) text, with the cursor at the end. Committed
/// text is written straight to the PTY — there is no editable buffer to
/// update, so the range arguments from the platform are effectively ignored.
/// This is the same approach terminal emulators like Alacritty use for IME.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        // The only "document" text we expose is the current preedit text.
        // `range` is in UTF-16 code units (the NSTextInputClient convention),
        // so we must slice the UTF-16 representation — never the raw `String`
        // bytes. Slicing a `String` by a UTF-16 index would land mid-character
        // for CJK text and panic (`byte index … is not a char boundary`),
        // which aborts the process under the panic=abort config. This is the
        // crash triggered when switching IMEs: IMK re-queries the current
        // character index with a stale range that doesn't align to byte
        // boundaries.
        let marked = self.marked_text.lock().clone().unwrap_or_default();
        let utf16: Vec<u16> = marked.encode_utf16().collect();
        let start = range.start.min(utf16.len());
        let end = range.end.min(utf16.len());
        if start >= end {
            Some(String::new())
        } else {
            String::from_utf16(&utf16[start..end]).ok()
        }
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        // Report a zero-length selection at the end of the (virtual) document
        // so the platform positions IME composition at the cursor. Length is
        // the current preedit text length in UTF-16 units.
        let marked_len = self
            .marked_text
            .lock()
            .as_ref()
            .map(|s| s.encode_utf16().count())
            .unwrap_or(0);
        Some(UTF16Selection {
            range: marked_len..marked_len,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        // Marked range covers the entire preedit text, expressed in UTF-16
        // units (the platform convention for NSTextInputClient ranges).
        self.marked_text.lock().as_ref().map(|s| {
            let len = s.encode_utf16().count();
            0..len
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.marked_text.lock().take().is_some();
        if changed {
            self.needs_repaint.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Commit: write the final text to the PTY and clear any preedit.
        // The range is ignored — the terminal has no editable buffer, so we
        // always insert at the cursor regardless of what the platform passes.
        if !text.is_empty() {
            self.write_user_bytes(text.as_bytes(), cx);
            self.session.scroll_to_bottom();
        }
        let had_marked = self.marked_text.lock().take().is_some();
        if had_marked || !text.is_empty() {
            self.needs_repaint.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Update the live preedit text. We do NOT write to the PTY here —
        // the text is only sent once the IME commits via `replace_text_in_range`.
        // An empty `new_text` cancels the composition (clears preedit).
        let new = if new_text.is_empty() {
            None
        } else {
            Some(new_text.to_string())
        };
        let changed = *self.marked_text.lock() != new;
        if changed {
            *self.marked_text.lock() = new;
            self.needs_repaint.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // Position the IME candidate window just past the end of any in-flight
        // preedit text so it doesn't overlap the composition itself; if there
        // is no preedit, anchor at the terminal cursor. We approximate the
        // preedit width as (char count * cell_width) which is accurate for
        // ASCII pinyin and CJK wide chars (each 2 cells) — close enough for
        // popup anchoring, the platform reflows the candidate window anyway.
        let cb = *self.cursor_bounds.lock();
        let mut origin_x = cb.origin.x;
        if let Some(marked) = self.marked_text.lock().as_ref() {
            // Count display columns: wide CJK chars take 2 cells, others 1.
            let cols: usize = marked
                .chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum();
            origin_x = cb.origin.x + self.cell_width * cols as f32;
        }
        Some(Bounds::new(
            point(origin_x, cb.origin.y),
            size(self.cell_width, self.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        // The terminal has no hit-testable character grid from the IME's
        // perspective; returning the end of the document is a safe default.
        self.marked_text
            .lock()
            .as_ref()
            .map(|s| s.encode_utf16().count())
    }
}

/// Paint the terminal cursor as one or more quads.
///
/// `focused` controls the cursor style: when the pane has keyboard focus the
/// cursor is rendered solid; when not focused it's rendered as a hollow
/// outline so the user can still see where the cursor is without it competing
/// for attention with the focused pane's solid cursor. There is no blinking.
#[allow(clippy::too_many_arguments)]
fn paint_cursor(
    shape: CursorShape,
    cx_x: Pixels,
    cx_y: Pixels,
    cell_width: Pixels,
    line_height: Pixels,
    focused: bool,
    window: &mut Window,
) {
    match shape {
        CursorShape::Block => {
            if focused {
                // Solid filled block, semi-transparent so the character
                // beneath remains visible.
                let c: Hsla = rgb(term_cursor()).into();
                window.paint_quad(fill(
                    Bounds::new(point(cx_x, cx_y), size(cell_width, line_height)),
                    c.opacity(0.5),
                ));
            } else {
                // Hollow outline so the unfocused pane's cursor stays
                // visible but clearly secondary.
                window.paint_quad(outline(
                    Bounds::new(point(cx_x, cx_y), size(cell_width, line_height)),
                    rgb(term_cursor()),
                    BorderStyle::Solid,
                ));
            }
        }
        CursorShape::HollowBlock => {
            // The requested shape is already hollow; render the outline in
            // both states (it's inherently non-solid).
            window.paint_quad(outline(
                Bounds::new(point(cx_x, cx_y), size(cell_width, line_height)),
                rgb(term_cursor()),
                BorderStyle::Solid,
            ));
        }
        CursorShape::Underline => {
            // For underline/beam there's no meaningful hollow variant, so
            // render the shape at full opacity when focused and dimmed when
            // not focused to convey the secondary state.
            let opacity = if focused { 1.0 } else { 0.4 };
            let c: Hsla = rgb(term_cursor()).into();
            window.paint_quad(fill(
                Bounds::new(
                    point(cx_x, cx_y + line_height - px(2.0)),
                    size(cell_width, px(2.0)),
                ),
                c.opacity(opacity),
            ));
        }
        CursorShape::Beam => {
            let opacity = if focused { 1.0 } else { 0.4 };
            let c: Hsla = rgb(term_cursor()).into();
            window.paint_quad(fill(
                Bounds::new(point(cx_x, cx_y), size(px(1.5), line_height)),
                c.opacity(opacity),
            ));
        }
        CursorShape::Hidden => {}
    }
}

/// Escape regex metacharacters in `s` so the resulting string is treated as
/// a literal substring by [`alacritty_terminal::term::search::RegexSearch`].
/// Mirrors `regex::escape` without pulling the `regex` crate as a direct dep.
fn escape_regex(s: &str) -> String {
    const METACHARS: &[char] = &[
        '\\', '.', '+', '*', '?', '(', ')', '[', ']', '{', '}', '$', '^', '|',
    ];
    let mut out = String::with_capacity(s.len() * 2);
    for c in s.chars() {
        if METACHARS.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Background color for a search-match highlight. The active match gets a
/// brighter accent-tinted color; non-active matches use a muted version.
fn search_match_color(active: bool) -> Hsla {
    // Reuse the accent-ish colors: active = a semi-transparent yellow/orange
    // that pops over the dark terminal bg; inactive = a dimmer variant.
    if active {
        let c: Hsla = rgb(0xFFD668FF).into();
        c.opacity(0.35)
    } else {
        let c: Hsla = rgb(0xFFD668FF).into();
        c.opacity(0.18)
    }
}
