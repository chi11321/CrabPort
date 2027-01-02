// Submodules — method groups split out of this file. Each file holds an
// `impl CrabportApp { ... }` block; the methods are reachable on
// `CrabportApp` because all `impl` blocks for the same type compose.
pub mod connection;
pub mod context;
pub mod groups;
pub mod hosts;
pub mod snippets;
pub mod ssh_import;
pub mod tabs;
pub mod tunnels;

pub use context::AppCtx;

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use crabport_core::t;

use crate::app_state::AppState;
use crate::color::*;
use crate::components::context_menu::ContextMenuController;
use crate::components::dialog::AlertController;
use crate::components::notification::{
    Notification, NotificationController, NotificationLevel, NotificationPosition,
};
use crate::layouts::command_palette::{CommandView, ConnectionType};
use crate::layouts::panel::PanelDrag;
use crate::layouts::sidebar::render_sidebar;
use crate::layouts::tabbar::render_tab_bar;
use crate::views::groups::GroupFormState;
use crate::views::sessions::ConnectionFormState;
use crate::views::sessions::ConnectionHost;
use crate::views::sessions::import::SshImportState;
use crate::views::sftp::SftpTabView;
use crate::views::terminal::TerminalView;
use crabport_core::{config, config::StartupPage};

// ---- MainAppHandle: process-global weak handle to the main CrabportApp ----

/// Process-global [`Global`] holding a weak handle to the main-window's
/// `CrabportApp` entity. Set by [`open_main_window`] once the entity is
/// constructed; read by the macOS `on_open_urls` / argv launch path so
/// the "Open in CrabPort" Finder entry point can drive
/// [`CrabportApp::add_tab_with_cwd`] without reaching into the window
/// hierarchy.
///
/// `WeakEntity` (not `Entity`) is deliberate: the main window stays alive
/// for the whole process lifetime on macOS (closing hides to the Dock),
/// so `upgrade()` only fails in the brief startup window before
/// [`open_main_window`] runs, or during a future multi-window refactor
/// where the window has been released. Callers handle `None` by falling
/// back to `open_main_window(cx)`.
#[derive(Clone, Default)]
pub struct MainAppHandle {
    pub weak: Option<WeakEntity<CrabportApp>>,
    pub window: Option<AnyWindowHandle>,
}

impl Global for MainAppHandle {}

/// Live session state preserved across macOS main-window close/reopen while
/// the window itself (Metal renderer, CAMetalLayer, glyph/SVG atlas, Taffy
/// layout tree, and all UI views) is completely destroyed to free memory.
pub(crate) struct ParkedMainState {
    pub sidebar_item: SidebarItem,
    pub tabs: Vec<Tab>,
    pub active_tab_id: u64,
    pub next_tab_id: u64,
    pub terminal_views: HashMap<u64, Entity<TerminalView>>,
    pub split_trees: HashMap<u64, crate::views::terminal::split::SplitTree>,
    pub pane_views: HashMap<u64, Entity<TerminalView>>,
    pub ai_panels: HashMap<u64, Entity<crate::views::panel::ai::AiPanel>>,
    pub next_pane_id: u64,
    pub last_focused_pane: Option<u64>,
    pub panel_active_tab: HashMap<u64, crate::views::panel::PanelKind>,
    pub panel_open: HashMap<u64, bool>,
    pub tunnels: Arc<crate::views::tunnels::TunnelRegistry>,
    pub transfers: Entity<crate::views::sftp::TransferCenter>,
    pub sftp_view: Option<Entity<SftpTabView>>,
    pub saved_bounds: WindowBounds,
}

#[derive(Default)]
struct ParkedMainSlot {
    state: Option<ParkedMainState>,
}

impl Global for ParkedMainSlot {}

/// Clean up a tab or pane whose backend exited while the main window was
/// closed/parked in macOS background so dead sessions are dropped immediately
/// and never reappear on reopen.
pub(crate) fn remove_parked_pane_or_tab(tab_id: u64, pane_id: Option<u64>, cx: &mut App) {
    if !cx.has_global::<ParkedMainSlot>() {
        return;
    }
    let Some(parked) = cx.global_mut::<ParkedMainSlot>().state.as_mut() else {
        return;
    };
    match pane_id {
        Some(pid) => {
            parked.pane_views.remove(&pid);
            if parked.last_focused_pane == Some(pid) {
                parked.last_focused_pane = None;
            }
            if let Some(tree) = parked.split_trees.remove(&tab_id) {
                if let Some(next_tree) = tree.remove_pane(pid) {
                    let active = next_tree.active_pane;
                    if let Some(v) = parked.pane_views.get(&active).cloned() {
                        parked.terminal_views.insert(tab_id, v);
                    }
                    parked.split_trees.insert(tab_id, next_tree);
                    return;
                }
            }
            // Last pane in tab closed → remove the whole tab (including its AI panel).
            parked.ai_panels.remove(&tab_id);
            parked.terminal_views.remove(&tab_id);
            parked.panel_active_tab.remove(&tab_id);
            parked.panel_open.remove(&tab_id);
            parked.tabs.retain(|t| t.id != tab_id);
            if parked.active_tab_id == tab_id {
                parked.active_tab_id = parked.tabs.last().map(|t| t.id).unwrap_or(0);
            }
        }
        None => {
            if let Some(tree) = parked.split_trees.remove(&tab_id) {
                for pid in tree.pane_ids() {
                    parked.pane_views.remove(&pid);
                    if parked.last_focused_pane == Some(pid) {
                        parked.last_focused_pane = None;
                    }
                }
            }
            parked.ai_panels.remove(&tab_id);
            parked.terminal_views.remove(&tab_id);
            parked.panel_active_tab.remove(&tab_id);
            parked.panel_open.remove(&tab_id);
            parked.tabs.retain(|t| t.id != tab_id);
            if parked.active_tab_id == tab_id {
                parked.active_tab_id = parked.tabs.last().map(|t| t.id).unwrap_or(0);
            }
        }
    }
}

/// Ask macOS libmalloc to release free heap pages back to the OS so background
/// memory footprint drops immediately after the window and Metal renderer are
/// destroyed.
#[cfg(target_os = "macos")]
fn release_macos_heap_pages() {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // SAFETY: Passing NULL requests pressure relief across all malloc zones
    // with `goal = 0` (release as much unused memory as possible). Standard
    // macOS libSystem API available since OS X 10.7.
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

// ---- CrabPortTab trait ----

pub trait CrabPortTab: 'static {
    fn close(&mut self);
}

// ---- App ----

actions!(
    app,
    [
        ToggleCommand,
        ToggleBlockMode,
        TerminalTab,
        TerminalShiftTab,
        TerminalIncreaseFont,
        TerminalDecreaseFont,
        TerminalResetFont,
        TerminalSearch,
        SplitVertical,
        SplitHorizontal,
        ClosePane,
    ]
);

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: u64,
    pub title: String,
    pub kind: TabKind,
    pub is_remote: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabKind {
    Home,
    Terminal,
    Sftp,
}

pub struct CrabportApp {
    pub sidebar_item: SidebarItem,
    pub tabs: Vec<Tab>,
    pub active_tab_id: u64,
    pub hovered_tab_id: Option<u64>,
    pub next_tab_id: u64,
    pub terminal_views: HashMap<u64, Entity<TerminalView>>,
    /// Single persistent SFTP tab view (id=1). Both left and right panels
    /// can independently connect to local or remote hosts.
    pub sftp_view: Entity<SftpTabView>,
    /// Per-tab split layout. Each terminal tab owns a [`SplitTree`] describing
    /// how its panes are arranged. Absent for non-terminal tabs and terminal
    /// tabs that haven't been split (a single pane is still tracked here so
    /// close/active-pane logic is uniform).
    pub split_trees: HashMap<u64, crate::views::terminal::split::SplitTree>,
    /// Every terminal pane's view, keyed by pane id (NOT tab id — a split tab
    /// has multiple panes). `terminal_views` (above) is kept in sync to point
    /// at the *active* pane's view so the existing toolbar / panel / SFTP /
    /// tunnel-borrow logic in `content.rs` keeps working without per-pane
    /// lookups.
    pub pane_views: HashMap<u64, Entity<TerminalView>>,
    /// Per-tab AI assistant panels, keyed by **tab id**. A single AI
    /// conversation spans all split panes inside a terminal tab so the agent
    /// can inspect and drive every connected terminal in that window. Entries
    /// are created on demand in `render` and dropped when the tab closes.
    pub ai_panels: HashMap<u64, Entity<crate::views::panel::ai::AiPanel>>,
    /// Monotonic pane-id counter, so pane ids are unique across the whole app
    /// (avoids id collisions in the gpui element-id space when a pane is
    /// moved between tabs in the future).
    pub next_pane_id: u64,
    /// The last terminal pane that had keyboard focus, tracked via each
    /// pane's `on_focused` callback. Unlike per-pane `is_focused`, this is
    /// **not** cleared when focus moves to a non-terminal element (e.g. the
    /// split-toolbar button), so `split_active_pane` can always split the
    /// pane the user was last typing in. Cleared/updated only when another
    /// terminal pane gains focus, or when the pane is closed.
    pub last_focused_pane: Option<u64>,
    /// Pane id to focus on the next render, set by `split_active_pane` so the
    /// newly-created pane receives keyboard focus (and its cursor becomes
    /// solid). Consumed in `render`.
    pub pending_focus_pane: Option<u64>,
    /// Active divider drag, if any. Set when the user presses on a split
    /// divider; the split container records its pixel extent so each
    /// mouse-move can convert the cursor position into a ratio.
    pub split_drag: Option<crate::views::terminal::split::SplitDrag>,
    pub hosts: Vec<ConnectionHost>,
    pub connection_form: Option<ConnectionFormState>,
    /// OpenSSH import preview state; `None` while the dialog is closed.
    pub ssh_import: Option<SshImportState>,
    /// Overlay host picker for "Split & Connect Host" (allows connecting any
    /// saved SSH / Telnet / Serial host or Local Terminal into a split pane).
    pub split_host_selector: Option<Entity<crate::components::host_selector::HostSelectorOverlay>>,
    /// Pending split target `(tab_id, target_pane_id, dir)` for `split_host_selector`.
    pub split_host_target: Option<(u64, u64, crate::views::terminal::split::SplitDir)>,
    /// Which right-hand panel pane the user last selected, keyed by tab id
    /// so each terminal connection keeps its own panel selection (e.g. one
    /// tab can show SFTP while another shows Tunnels). Stored as a semantic
    /// [`PanelKind`] (not a positional index) so the selection survives
    /// switches between terminal backends whose pane sets differ (e.g. SSH
    /// shows all four; Telnet shows only History + Snippets). Lookups fall
    /// back to the default [`PanelKind`] for tabs that haven't been visited.
    pub panel_active_tab: HashMap<u64, crate::views::panel::PanelKind>,
    /// Per-tab right-panel visibility toggle, keyed by tab id. `None` means
    /// "use the default" (open) for tabs that haven't been toggled yet; this
    /// keeps the HashMap small — most users never toggle it and we don't
    /// need an entry per tab. Set by the panel toggle button in the
    /// terminal split-toolbar; read in `render_content` to decide whether
    /// the right-hand panel is shown.
    pub panel_open: HashMap<u64, bool>,
    /// Live panel resize drag state. When `Some`, the panel width tracks the
    /// cursor. On mouse-up the final width is persisted to config and this
    /// is cleared.
    pub panel_drag: Option<PanelDrag>,
    /// Tunnel form window state (singleton dialog for creating/editing a
    /// tunnel config). `None` when the dialog is closed.
    pub tunnel_form: Option<crate::views::tunnels::TunnelFormState>,
    /// Snippet form window state (singleton dialog for creating/editing a
    /// snippet). `None` when the dialog is closed.
    pub snippet_form: Option<crate::views::snippets::SnippetFormState>,
    /// Group form window state (singleton dialog for creating / renaming a
    /// group). Shared across all collection kinds (Host / Snippet / Tunnel);
    /// `None` when the dialog is closed.
    pub group_form: Option<GroupFormState>,
    /// Single entry point for all long-lived shared services: global overlay
    /// controllers (alert / context-menu / notifications), the tunnel
    /// registry, the command palette, and the side-panel + sidebar views.
    /// Child modules reach them via `self.app_ctx.<field>`.
    pub app_ctx: AppCtx,
    wired: bool,
    /// Tab id that currently holds focus. Used to focus the terminal only on
    /// actual tab switches instead of every render (which would steal focus
    /// from overlays like SFTP/command palette/connection form).
    last_focused_tab_id: Option<u64>,
    /// Focus handle for the app root. Tracked on the root div so that
    /// keyboard actions (e.g. ToggleCommand via Cmd+K) are dispatched even
    /// when no child element has focus.
    focus_handle: FocusHandle,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SidebarItem {
    Sessions,
    Tunnels,
    Snippets,
    History,
}

impl SidebarItem {
    pub fn label(&self) -> SharedString {
        match self {
            SidebarItem::Sessions => t!("sidebar.sessions").into(),
            SidebarItem::Tunnels => t!("sidebar.tunnels").into(),
            SidebarItem::Snippets => t!("sidebar.snippets").into(),
            SidebarItem::History => t!("sidebar.history").into(),
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            SidebarItem::Sessions => "icons/monitor-cloud.svg",
            SidebarItem::Tunnels => "icons/waypoints.svg",
            SidebarItem::Snippets => "icons/braces.svg",
            SidebarItem::History => "icons/clock.svg",
        }
    }

    pub fn all() -> [SidebarItem; 4] {
        [
            SidebarItem::Sessions,
            SidebarItem::Tunnels,
            SidebarItem::Snippets,
            SidebarItem::History,
        ]
    }
}

impl CrabportApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_or_restore(None, window, cx)
    }

    pub(crate) fn new_or_restore(
        parked: Option<ParkedMainState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // ---- Construct fresh UI entities (all live in `AppCtx`) ----
        let command_palette = cx.new(|cx| CommandView::new(window, cx));
        let sftp_panel = cx.new(|_cx| crate::views::panel::sftp::SftpPanel::new());
        let snippets_panel =
            cx.new(|_cx| crate::views::panel::snippets_panel::SnippetsPanel::new());
        let history_panel =
            cx.new(|_cx| crate::views::panel::history_command_panel::HistoryCommandPanel::new());
        let tunnels_panel = cx.new(|_cx| crate::views::panel::tunnels_panel::TunnelsPanel::new());
        let app_weak = cx.entity().downgrade();
        let sessions_view =
            cx.new(|_cx| crate::views::sessions::SessionsView::new(app_weak.clone()));
        let snippets_view =
            cx.new(|_cx| crate::views::snippets::SnippetsView::new(app_weak.clone()));
        let tunnels_view =
            cx.new(|_cx| crate::views::tunnels::TunnelsView::new(app_weak.clone()));
        let history_view = cx.new(|_cx| crate::views::history::HistoryView::new());
        let alert = cx.new(|_cx| AlertController::new());
        let context_menu = cx.new(|_cx| ContextMenuController::new());
        let tooltip = cx.new(|_cx| crate::components::tooltip::TooltipController::new());
        let notifications =
            cx.new(|_cx| NotificationController::new(NotificationPosition::BottomRight));
        let disk_popover = cx.new(|_cx| {
            crate::views::terminal::disk_popover::DiskPopover::new(app_weak.clone())
        });
        let split_resizes = cx.new(|_cx| crate::app::context::SplitResizeStore::default());

        // Read persisted hosts through the shared global store.
        let store = AppState::store(cx);
        let hosts: Vec<ConnectionHost> = store
            .lock()
            .hosts()
            .unwrap_or_default()
            .into_iter()
            .map(ConnectionHost::from)
            .collect();

        if let Some(parked) = parked {
            let sftp_view = match parked.sftp_view {
                Some(view) => {
                    view.update(cx, |v, cx| v.resume_from_background(cx));
                    view
                }
                None => cx.new(|_cx| SftpTabView::new()),
            };
            let app_ctx = AppCtx {
                alert,
                context_menu,
                tooltip,
                notifications,
                transfers: parked.transfers,
                disk_popover,
                tunnels: parked.tunnels,
                command_palette,
                sftp_panel,
                snippets_panel,
                history_panel,
                tunnels_panel,
                sessions_view,
                snippets_view,
                tunnels_view,
                history_view,
                split_resizes,
            };
            return Self {
                sidebar_item: parked.sidebar_item,
                tabs: parked.tabs,
                active_tab_id: parked.active_tab_id,
                hovered_tab_id: None,
                next_tab_id: parked.next_tab_id,
                terminal_views: parked.terminal_views,
                sftp_view,
                split_trees: parked.split_trees,
                pane_views: parked.pane_views,
                ai_panels: parked.ai_panels,
                next_pane_id: parked.next_pane_id,
                last_focused_pane: parked.last_focused_pane,
                pending_focus_pane: None,
                split_drag: None,
                hosts,
                connection_form: None,
                ssh_import: None,
                split_host_selector: None,
                split_host_target: None,
                panel_active_tab: parked.panel_active_tab,
                panel_open: parked.panel_open,
                panel_drag: None,
                tunnel_form: None,
                snippet_form: None,
                group_form: None,
                app_ctx,
                wired: false,
                last_focused_tab_id: None,
                focus_handle: cx.focus_handle().tab_stop(true),
            };
        }

        let home_tab = Tab {
            id: 0,
            title: "Home".into(),
            kind: TabKind::Home,
            is_remote: false,
        };
        let sftp_tab = Tab {
            id: 1,
            title: "SFTP".into(),
            kind: TabKind::Sftp,
            is_remote: false,
        };
        let sftp_view = cx.new(|_cx| SftpTabView::new());
        let transfers = cx.new(|_cx| crate::views::sftp::TransferCenter::new(tooltip.clone()));
        let tunnels = Arc::new(crate::views::tunnels::TunnelRegistry::new());

        // Load persisted tunnel configs from the store. Tunnels start in the
        // stopped state — the user starts them explicitly from the Tunnels
        // view or a terminal panel.
        let tunnel_configs = store.lock().tunnels().unwrap_or_default();
        tunnels.set_configs(tunnel_configs);

        let app_ctx = AppCtx {
            alert,
            context_menu,
            tooltip,
            notifications,
            transfers,
            disk_popover,
            tunnels,
            command_palette,
            sftp_panel,
            snippets_panel,
            history_panel,
            tunnels_panel,
            sessions_view,
            snippets_view,
            tunnels_view,
            history_view,
            split_resizes,
        };

        AppState::set_main_app(cx.entity().downgrade(), cx);

        // Optional startup S3 sync: runs completely off the UI thread when
        // enabled and configured, silently refreshing local state on pull or
        // surfacing a gentle notification if a conflict needs user attention.
        let sync_cfg = config::with(|c| c.sync.clone());
        if sync_cfg.enabled && sync_cfg.auto_sync_on_startup && !sync_cfg.endpoint.is_empty() {
            let store_for_sync = store.clone();
            let notif_ent = app_ctx.notifications.clone();
            cx.spawn(async move |_this, cx| {
                let res = smol::unblock(move || {
                    crabport_core::sync::sync_now(&sync_cfg, &store_for_sync)
                })
                .await;
                match res {
                    Ok(crabport_core::sync::SyncOutcome::Pulled(_))
                    | Ok(crabport_core::sync::SyncOutcome::Merged(_)) => {
                        let _ = cx.update(|cx| {
                            AppState::notify_sync_applied(cx);
                            notif_ent.update(cx, |n, cx| {
                                n.show(
                                    Notification::new(t!("window.settings.sync.title").to_string())
                                        .level(NotificationLevel::Success)
                                        .message(
                                            t!("window.settings.sync.status_pulled").to_string(),
                                        ),
                                    cx,
                                );
                            });
                        });
                    }
                    Ok(crabport_core::sync::SyncOutcome::Conflict(_)) => {
                        let _ = cx.update(|cx| {
                            notif_ent.update(cx, |n, cx| {
                                n.show(
                                    Notification::new(
                                        t!("window.settings.sync.conflict_title").to_string(),
                                    )
                                    .level(NotificationLevel::Warning)
                                    .message(
                                        t!("window.settings.sync.conflict_startup_hint")
                                            .to_string(),
                                    ),
                                    cx,
                                );
                            });
                        });
                    }
                    Ok(crabport_core::sync::SyncOutcome::UpToDate(_))
                    | Ok(crabport_core::sync::SyncOutcome::Pushed(_)) => {}
                    Err(err) => {
                        tracing::warn!("startup S3 sync failed: {err}");
                    }
                }
            })
            .detach();
        }

        Self {
            sidebar_item: SidebarItem::Sessions,
            tabs: vec![home_tab, sftp_tab],
            active_tab_id: 0,
            hovered_tab_id: None,
            next_tab_id: 2,
            terminal_views: HashMap::new(),
            sftp_view,
            split_trees: HashMap::new(),
            pane_views: HashMap::new(),
            ai_panels: HashMap::new(),
            next_pane_id: 1,
            last_focused_pane: None,
            pending_focus_pane: None,
            split_drag: None,
            hosts,
            connection_form: None,
            ssh_import: None,
            split_host_selector: None,
            split_host_target: None,
            panel_active_tab: HashMap::new(),
            panel_open: HashMap::new(),
            panel_drag: None,
            tunnel_form: None,
            snippet_form: None,
            group_form: None,
            app_ctx,
            wired: false,
            last_focused_tab_id: None,
            focus_handle: cx.focus_handle().tab_stop(true),
        }
    }

    /// Reload hosts and tunnel configurations from SQLite after an S3 sync
    /// pull or smart merge. Called via [`AppState::notify_sync_applied`].
    pub fn reload_after_sync(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        if let Ok(all) = store.lock().hosts() {
            self.hosts = all.into_iter().map(ConnectionHost::from).collect();
        }
        if let Ok(tunnels) = store.lock().tunnels() {
            self.app_ctx.tunnels.set_configs(tunnels);
        }
        cx.notify();
    }

    /// Park all live sessions (terminals, split trees, tunnels, transfers,
    /// active remote SFTP connections, AI conversations) into `ParkedMainSlot`
    /// and release every UI-only cache before the macOS window is destroyed.
    #[cfg(target_os = "macos")]
    pub(crate) fn park_for_background(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Release UI caches & window subscriptions on every live terminal pane.
        for view in self.pane_views.values() {
            view.update(cx, |v, cx| v.prepare_for_background(cx));
        }
        // Release window-bound InputState/TextareaState on every AI panel.
        for panel in self.ai_panels.values() {
            panel.update(cx, |p, _| p.prepare_for_background());
        }
        // Dismiss any open TransferCenter popover while preserving jobs/history.
        self.app_ctx
            .transfers
            .update(cx, |t, _| t.prepare_for_background());
        // Only keep `SftpTabView` parked if it holds an active remote SSH
        // session; otherwise drop it completely to free its memory.
        let keep_sftp = self
            .sftp_view
            .read_with(cx, |v, _| v.has_remote_connection());
        let parked_sftp = if keep_sftp {
            self.sftp_view
                .update(cx, |v, cx| v.prepare_for_background(cx));
            Some(self.sftp_view.clone())
        } else {
            self.sftp_view
                .update(cx, |v, cx| v.prepare_for_background(cx));
            None
        };

        let parked = ParkedMainState {
            sidebar_item: self.sidebar_item,
            tabs: std::mem::take(&mut self.tabs),
            active_tab_id: self.active_tab_id,
            next_tab_id: self.next_tab_id,
            terminal_views: std::mem::take(&mut self.terminal_views),
            split_trees: std::mem::take(&mut self.split_trees),
            pane_views: std::mem::take(&mut self.pane_views),
            ai_panels: std::mem::take(&mut self.ai_panels),
            next_pane_id: self.next_pane_id,
            last_focused_pane: self.last_focused_pane.take(),
            panel_active_tab: std::mem::take(&mut self.panel_active_tab),
            panel_open: std::mem::take(&mut self.panel_open),
            tunnels: self.app_ctx.tunnels.clone(),
            transfers: self.app_ctx.transfers.clone(),
            sftp_view: parked_sftp,
            saved_bounds: window.window_bounds(),
        };

        // Drop any open modal/form state and host list caches.
        self.hosts.clear();
        self.hosts.shrink_to_fit();
        self.connection_form = None;
        self.ssh_import = None;
        self.split_host_selector = None;
        self.split_host_target = None;
        self.tunnel_form = None;
        self.snippet_form = None;
        self.group_form = None;
        self.split_drag = None;
        self.panel_drag = None;

        cx.set_global(ParkedMainSlot {
            state: Some(parked),
        });
        cx.set_global(MainAppHandle {
            weak: None,
            window: None,
        });
        AppState::clear_caches(cx);
        crate::components::scroll::clear_window_scroll_lock(window.window_handle().window_id(), cx);
        tracing::info!("app: parked live sessions and released UI state for macOS background");
    }

    /// Wire cross-entity callbacks. Called once after construction.
    /// When `restored` is `true` (macOS reopen from background), rebinds
    /// existing terminal callbacks and skips first-launch startup actions.
    pub fn wire(&mut self, restored: bool, cx: &mut Context<Self>) {
        if self.wired {
            return;
        }
        self.wired = true;

        let cmd_weak = self.app_ctx.command_palette.downgrade();
        let app_weak = cx.entity().downgrade();

        // Hand a weak app handle to the tunnels panel so its per-row star
        // toggle can drive favorite toggles without forming a reference cycle.
        self.app_ctx
            .tunnels_panel
            .update(cx, |p, _cx| p.set_app(app_weak.clone()));

        // ---- Command palette callbacks (weak handles → zero ref cycles) ----
        let cmd_for_close = cmd_weak.clone();
        let cmd_for_new = cmd_weak.clone();
        let cmd_for_host = cmd_weak;
        let app_for_new = app_weak.clone();
        let app_for_host = app_weak;
        self.app_ctx.command_palette.update(cx, move |cmd, _cx| {
            cmd.set_on_close({
                let c = cmd_for_close;
                move |_, cx| {
                    let _ = c.update(cx, |cmd, cx| cmd.close(cx));
                }
            });
            cmd.set_on_new_connection({
                let c = cmd_for_new;
                let a = app_for_new;
                move |ct, w, cx| {
                    match ct {
                        ConnectionType::LocalTerminal => {
                            let _ = a.update(cx, |app, cx| {
                                app.add_tab(cx);
                            });
                        }
                        ConnectionType::SFTP => {
                            let _ = a.update(cx, |app, cx| {
                                app.activate_tab(1);
                                cx.notify();
                            });
                        }
                        _ => {
                            let kind = match ct {
                                ConnectionType::SSH => {
                                    Some(crate::views::sessions::ConnectionKind::SSH)
                                }
                                ConnectionType::Telnet => {
                                    Some(crate::views::sessions::ConnectionKind::Telnet)
                                }
                                ConnectionType::Serial => {
                                    Some(crate::views::sessions::ConnectionKind::Serial)
                                }
                                _ => None,
                            };
                            let _ = a.update(cx, |app, _cx| {
                                app.activate_tab(0);
                                app.sidebar_item = SidebarItem::Sessions;
                            });
                            let _ = a.update(cx, |app, cx| {
                                app.open_connection_form_with_kind(kind, w, cx);
                            });
                        }
                    }
                    let _ = c.update(cx, |cmd, cx| cmd.close(cx));
                }
            });
            cmd.set_on_select_host({
                let c = cmd_for_host;
                let a = app_for_host;
                move |host_id, _w, cx| {
                    let _ = a.update(cx, |app, cx| {
                        if host_id >= 0 {
                            app.connect_to_host(host_id, cx);
                        }
                    });
                    let _ = c.update(cx, |cmd, cx| cmd.close(cx));
                }
            });
        });

        if restored {
            self.rebind_restored_terminals(cx);
        } else {
            // Kick off a background check for a newer GitHub release. If one
            // exists, a non-auto-dismissing toast with a "详情" button appears.
            crate::version_check::check_for_updates(self.app_ctx.notifications.clone(), cx);

            // Apply the persisted startup page on fresh launch only.
            self.apply_startup_page(cx);
        }
    }

    /// Resolve [`AppearanceConfig::startup`] into the launch view. Called
    /// once from `wire`. Falls back to `Home` (the default tab) when the
    /// configured page is `Home`, when a `Session(id)` no longer exists in
    /// the store, or when any error occurs — so a corrupted or stale
    /// `config.toml` can never brick the app at launch.
    ///
    /// This is the authoritative launch-time resolver: the Settings UI's
    /// dropdown separately normalizes a stale id for display, but the
    /// actual navigation happens here.
    fn apply_startup_page(&mut self, cx: &mut Context<Self>) {
        let page = config::snapshot().appearance.startup.page.clone();
        match page {
            StartupPage::Home => {
                // Home is the default tab (id=0) — no action needed.
                tracing::debug!("apply_startup_page: Home");
            }
            StartupPage::Sftp => {
                tracing::debug!("apply_startup_page: Sftp");
                self.activate_tab(1);
            }
            StartupPage::LocalTerminal => {
                tracing::debug!("apply_startup_page: LocalTerminal");
                self.add_tab(cx);
            }
            StartupPage::Session(host_id) => {
                let exists = self.hosts.iter().any(|h| h.id == host_id)
                    || AppState::store(cx)
                        .lock()
                        .find_host(host_id)
                        .ok()
                        .flatten()
                        .is_some();
                if exists {
                    tracing::debug!("apply_startup_page: Session({host_id}) — connecting");
                    self.connect_to_host(host_id, cx);
                } else {
                    // Host was deleted since the user last picked it —
                    // fall back to Home (the default tab) and clear the
                    // stale id from config so the next launch doesn't
                    // try the same dead host again.
                    tracing::info!(
                        "apply_startup_page: Session({host_id}) not found — falling back to Home"
                    );
                    let _ = config::update(|cfg| {
                        cfg.appearance.startup.page = StartupPage::Home;
                    });
                }
            }
        }
        cx.notify();
    }

    // -- Helpers --

    pub(crate) fn toggle_block_mode(
        &mut self,
        _: &ToggleBlockMode,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = config::update(|cfg| {
            cfg.appearance.terminal.block_mode = !cfg.appearance.terminal.block_mode;
        });
        cx.notify();
        cx.refresh_windows();
    }
}

impl Render for CrabportApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = cx.entity().clone();
        let show_sidebar = self.is_home_active();

        // Only clone & sort hosts for the command palette when it is actually
        // open — avoids per-frame Vec clones + sorts on idle renders.
        if self.app_ctx.command_palette.read(cx).is_open() {
            let mut sorted_hosts: Vec<ConnectionHost> = self.hosts.clone();
            sorted_hosts.sort_by(|a, b| {
                b.favorite
                    .cmp(&a.favorite)
                    .then_with(|| b.last_login.cmp(&a.last_login))
            });
            self.app_ctx.command_palette.update(cx, |cmd, _cx| {
                cmd.set_hosts(sorted_hosts);
            });
        }

        // ---- Content view ----
        // Pre-read tunnel state only on views that actually consume it (the
        // full-page Tunnels view or a terminal tab's right-hand panel) so
        // Sessions / Snippets / History renders don't clone every TunnelView.
        let needs_tunnels = !show_sidebar || self.sidebar_item == SidebarItem::Tunnels;
        let tunnel_list = if needs_tunnels {
            self.app_ctx.tunnels.list()
        } else {
            Vec::new()
        };
        let tunnel_form_state = self.tunnel_form.clone();
        let snippet_form_state = self.snippet_form.clone();
        let group_form_state = self.group_form.clone();
        let ssh_import_state = self.ssh_import.clone();
        let panel_active_tab = self
            .panel_active_tab
            .get(&self.active_tab_id)
            .copied()
            .unwrap_or_else(|| {
                // No pick for this tab yet: fall back to the configured
                // default page (`appearance.terminal.panel_page`).
                crate::views::panel::PanelKind::from_config(crabport_core::config::with(|cfg| {
                    cfg.appearance.terminal.panel_page
                }))
            });
        // Panel width: live drag value takes priority; otherwise read the
        // persisted config value (clamped to a sane range). The max is also
        // bounded by 2/3 of the window width so the terminal stays usable.
        let win_w = f32::from(_window.viewport_size().width);
        let eff_max = crate::layouts::panel::effective_max_panel_width(win_w);
        let panel_width = self.panel_drag.map_or_else(
            || {
                crabport_core::config::with(|cfg| {
                    cfg.appearance
                        .panel_width
                        .clamp(crate::layouts::panel::MIN_PANEL_WIDTH, eff_max)
                })
            },
            |drag| drag.width,
        );
        let panel_dragging = self.panel_drag.is_some();
        // Read the active tab's right-panel visibility toggle. `None` means
        // "use the default" for tabs that haven't been toggled yet — the
        // default comes from the Settings > Terminal > "expand panel on
        // connect" option, so the user can opt out of the auto-expand
        // behavior globally while still being able to override it per-tab
        // via the toolbar toggle button.
        let panel_open_default =
            crabport_core::config::with(|cfg| cfg.appearance.terminal.expand_panel_on_connect);
        let panel_open = self
            .panel_open
            .get(&self.active_tab_id)
            .copied()
            .unwrap_or(panel_open_default);
        // The AI panel belongs to a terminal tab and can access every split
        // pane inside that tab. Created on first use and dropped when the tab
        // closes.
        let active_ai_panel = self
            .split_trees
            .contains_key(&self.active_tab_id)
            .then(|| self.ai_panel_for(self.active_tab_id, cx))
            .flatten();

        let content = crate::layouts::content::render_content(
            self.sidebar_item,
            &handle,
            &self.tabs,
            self.active_tab_id,
            &self.terminal_views,
            &self.split_trees,
            &self.pane_views,
            &self.sftp_view,
            &self.hosts,
            self.connection_form.as_ref(),
            panel_active_tab,
            panel_open,
            tunnel_list,
            tunnel_form_state,
            snippet_form_state,
            panel_width,
            panel_dragging,
            active_ai_panel.as_ref(),
            &self.app_ctx,
            _window,
            cx,
        );

        // Focus the active terminal tab only when the active tab actually
        // changes — not on every render. Otherwise we'd steal focus from the
        // SFTP panel, command palette, connection form, etc.
        if self.last_focused_tab_id != Some(self.active_tab_id) {
            let active = self.tabs.iter().find(|t| t.id == self.active_tab_id);
            if let Some(tab) = active
                && tab.kind == TabKind::Terminal
                && let Some(entity) = self.terminal_views.get(&tab.id).cloned()
            {
                let fh = entity.update(cx, |view, cx| view.ensure_blocks_focus_handle(_window, cx));
                _window.focus(&fh, cx);
            }
            self.last_focused_tab_id = Some(self.active_tab_id);
        }

        // Move keyboard focus to a freshly-split pane (set by
        // `split_active_pane`) so the user can immediately type into the new
        // pane and its cursor renders solid.
        if let Some(pane_id) = self.pending_focus_pane.take() {
            if let Some(view) = self.pane_views.get(&pane_id).cloned() {
                let fh = view.update(cx, |view, cx| view.ensure_blocks_focus_handle(_window, cx));
                _window.focus(&fh, cx);
            }
        }

        let handle_for_close = handle.clone();
        let on_tab_close: Rc<dyn Fn(u64, &mut Window, &mut App)> = Rc::new(move |id, _w, cx| {
            handle_for_close.update(cx, |app, cx| {
                app.close_active_pane_or_tab(id, cx);
            });
        });

        let active_sftp_terminal = self
            .split_trees
            .get(&self.active_tab_id)
            .and_then(|tree| self.pane_views.get(&tree.active_pane))
            .or_else(|| self.terminal_views.get(&self.active_tab_id))
            .map(|e| e.downgrade());

        // ---- Root ----
        // Full-width top titlebar / tab bar spans edge-to-edge so the pinned
        // Home tab stays anchored next to the macOS traffic lights (or the
        // Windows/Linux app logo) with zero horizontal slide when switching
        // tabs. The Home navigation sidebar slides smoothly beneath it.
        crate::views::sftp::external_drag::attach_external_sftp_drag(
            div()
                .id("app-root")
                .size_full()
                .bg(bg_base_rgba())
                .flex()
                .flex_col()
                .key_context("App")
                .track_focus(&self.focus_handle)
                .on_action(cx.listener(Self::toggle_command))
                .on_action(cx.listener(Self::toggle_block_mode)),
            self.app_ctx.transfers.clone(),
            active_sftp_terminal,
            _window,
            cx,
        )
            // -- Full-width top tab bar --
            .child(render_tab_bar(
                &handle,
                &self.tabs,
                self.active_tab_id,
                on_tab_close,
            ))
            // -- Main body: Home sidebar + active content --
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .child(render_sidebar(self.sidebar_item, show_sidebar, &handle))
                    .child(content),
            )
            // -- Command palette --
            .child(self.app_ctx.command_palette.clone())
            // -- Global alert dialog (host-key prompts, etc.) --
            .child(self.app_ctx.alert.clone())
            // -- Global context menu --
            .child(self.app_ctx.context_menu.clone())
            // -- Global toast notifications --
            .child(self.app_ctx.notifications.clone())
            // -- Global SFTP transfer-history popover --
            .child(self.app_ctx.transfers.clone())
            // -- Global toolbar disk-usage popover --
            .child(self.app_ctx.disk_popover.clone())
            // -- Group form overlay (new / rename group, shared across kinds) --
            .when_some(group_form_state, |el, state| {
                el.child(crate::views::groups::GroupFormView::new(
                    &state,
                    handle.clone(),
                ))
            })
            // -- OpenSSH import preview overlay --
            .when_some(ssh_import_state, |el, state| {
                el.child(crate::views::sessions::import::SshImportView::new(
                    &state,
                    handle.clone(),
                ))
            })
            // -- Split & Connect Host selector overlay --
            .when_some(self.split_host_selector.clone(), |el, selector| {
                el.child(selector)
            })
            // -- Global tooltip (rendered last so tooltips always float above popovers) --
            .child(self.app_ctx.tooltip.clone())
    }
}

// ---------------------------------------------------------------------------
// Main window construction
// ---------------------------------------------------------------------------

/// Open the main terminal window.
///
/// This is the heavy window — owns the `CrabportApp` root view (tabs,
/// terminals, SFTP, command palette, etc.). Constructed directly here rather
/// than going through `crate::windows::focus_or_open`, because the main
/// window is neither singleton-managed nor lightweight.
///
/// Cross-window sharing still happens via `App`-level globals: `AppState`
/// for the persistent store, `WindowRegistry` for singleton auxiliary
/// windows.
pub fn open_main_window(cx: &mut App) {
    open_main_window_with_path(None, cx)
}

/// Open the main window, and if `initial_path` is given, also open a
/// local-terminal tab cd'd into that path. This is the macOS "Open in
/// CrabPort" entry point for the **first-launch** case: `main.rs`
/// inspects `std::env::args()` before the run loop starts, and if a
/// path argument is present, passes it here so the very first thing
/// the user sees is a terminal in the right folder (instead of Home
/// → user has to manually open a new tab).
///
/// The `on_open_urls` path (Finder drop on a running app) routes
/// through [`handle_open_urls`] instead, which talks to the already-
/// constructed `CrabportApp`.
pub fn open_main_window_with_path(initial_path: Option<PathBuf>, cx: &mut App) {
    crate::blocks_catalog::init_on_startup();
    // Reclaim any parked live sessions (from a prior macOS window close to
    // Dock) so we reopen at the same bounds with all terminals/tunnels intact.
    let parked = if cx.has_global::<ParkedMainSlot>() {
        cx.global_mut::<ParkedMainSlot>().state.take()
    } else {
        None
    };
    let bounds = parked
        .as_ref()
        .map(|p| p.saved_bounds)
        .unwrap_or_else(|| WindowBounds::centered(None, size(px(1200.0), px(800.0)), cx));

    let options = WindowOptions {
        window_bounds: Some(bounds),
        // Hide the system title bar on every platform so our in-app tab
        // bar fills the full window height, while still supplying a window
        // title (used by the taskbar,Expose, window switcher, etc.).
        //
        // - **macOS**: `appears_transparent: true` makes the system title
        //   bar transparent (we draw our own) and `traffic_light_position`
        //   offsets the close/min/max buttons over our tab bar.
        // - **Windows**: `appears_transparent: true` flips GPUI's internal
        //   `hide_title_bar` flag (see `platform/windows/window.rs`), which
        //   strips the `WS_CAPTION`/`WS_SYSMENU` styling so Windows draws
        //   no title bar at all. The default (`titlebar: Some(..)` with
        //   `appears_transparent: false`) keeps the native title bar —
        //   so we must set this explicitly on Windows, not just on macOS.
        // - **Linux**: the `appears_transparent` field is ignored for
        //   Wayland/X11; we use `window_decorations` below instead. The
        //   `title` is still read and applied to the WM_NAME property.
        titlebar: Some(TitlebarOptions {
            title: Some(t!("tab_bar.title").to_string().into()),
            appears_transparent: true,
            #[cfg(target_os = "macos")]
            traffic_light_position: Some(point(px(12.0), px(14.0))),
            ..Default::default()
        }),
        // macOS: tell AppKit that CrabPort owns titlebar dragging so dragging
        // a tab chip in the top bar never fights native window movement (and
        // eliminates macOS's titlebar click delay). Empty tab-bar space drives
        // window dragging explicitly via `Window::start_window_move`.
        #[cfg(target_os = "macos")]
        app_owns_titlebar_drag: true,
        // On Linux we request client-side decorations so the compositor
        // stops drawing its server-side title bar, letting our in-app
        // tab bar fill the full window height.
        #[cfg(target_os = "linux")]
        window_decorations: Some(WindowDecorations::Client),
        window_min_size: Some(Size {
            width: px(860.0),
            height: px(520.0),
        }),
        ..Default::default()
    };

    cx.open_window(options, move |_window, cx| {
        cx.new(move |cx| {
            let restored = parked.is_some();
            let app = cx.new(|cx| CrabportApp::new_or_restore(parked, _window, cx));
            app.update(cx, |app, cx| app.wire(restored, cx));

            // Publish weak handles to the main `CrabportApp` + its window so
            // `reopen_main_window_if_closed`, `handle_open_urls`, and SFTP
            // background callbacks can reach the live window cleanly.
            cx.set_global(MainAppHandle {
                weak: Some(app.downgrade()),
                window: Some(_window.window_handle()),
            });

            // First-launch argv / open-url path: open a local-terminal tab in
            // the requested folder right away.
            if let Some(path) = initial_path.clone() {
                app.update(cx, |app, cx| {
                    app.add_tab_with_cwd(Some(path), cx);
                });
            }

            // Window-close behavior differs by platform:
            //
            // - **macOS**: closing the main window genuinely closes and drops
            //   the `Window`, `MacWindow`, `MetalRenderer`, `CAMetalLayer`,
            //   glyph/SVG `MetalSpriteAtlas`, Taffy layout engine, and every
            //   UI-only view/controller — releasing UI & GPU memory while
            //   residing in the Dock. Live backend sessions (active terminals,
            //   split panes, SSH tunnels, SFTP transfers, remote SFTP tab
            //   sessions, AI conversations) are parked in `ParkedMainSlot`
            //   with their UI caches cleared and frame pumps paused; clicking
            //   the Dock icon (`on_reopen`) opens a fresh window and restores
            //   them instantaneously.
            //
            // - **Windows / Linux**: closing the main window quits the app,
            //   matching native conventions.
            #[cfg(target_os = "macos")]
            {
                let app_for_close = app.downgrade();
                _window.on_window_should_close(cx, move |window, cx| {
                    if let Some(app) = app_for_close.upgrade() {
                        app.update(cx, |app, cx| {
                            app.park_for_background(window, cx);
                        });
                    }
                    // Give GPUI a brief beat to finish releasing `Window`,
                    // `MacWindow`, and `MetalRenderer`, then ask libmalloc to
                    // return freed heap pages to macOS.
                    cx.spawn(async move |_cx| {
                        smol::Timer::after(std::time::Duration::from_millis(80)).await;
                        release_macos_heap_pages();
                    })
                    .detach();
                    true
                });
            }
            #[cfg(not(target_os = "macos"))]
            {
                cx.on_release(|_, cx| {
                    cx.quit();
                })
                .detach();
            }

            gpui_component::Root::new(app, _window, cx)
        })
    })
    .detach();
}

/// Restore or reopen the main window on macOS when the user clicks the Dock
/// icon (`Application::on_reopen`).
///
/// If the main window is still open, activates and focuses it. If the main
/// window was closed to background (releasing its Metal renderer & UI tree
/// while parking live sessions in `ParkedMainSlot`), opens a fresh main window
/// and re-hydrates every live session cleanly.
pub fn reopen_main_window_if_closed(cx: &mut App) {
    let existing = cx
        .try_global::<MainAppHandle>()
        .and_then(|h| h.weak.as_ref()?.upgrade().zip(h.window));
    if let Some((_app, win_handle)) = existing {
        cx.activate(true);
        let _ = win_handle.update(cx, |_, window, _cx| window.activate_window());
        return;
    }
    cx.activate(true);
    open_main_window(cx);
}

/// Handle URLs received via macOS `application:openURLs:` (or the
/// Windows/Linux equivalents wired through GPUI's `on_open_urls`).
///
/// This is the "app already running" half of the "Open in CrabPort"
/// entry point. The other half (first launch) is handled in `main.rs`
/// via `std::env::args()` + [`open_main_window_with_path`].
///
/// Recognised URL shapes:
/// - `file:///absolute/path` → folder (or file's parent) opened in a
///   new local-terminal tab. This is what macOS LaunchServices delivers
///   when the user invokes a Service / drag-and-drop on a folder and the
///   app is already running.
/// - `crabport:///absolute/path` → same as above, via our own URL
///   scheme (`CFBundleURLSchemes = [crabport]` in `Info.plist`).
/// - `crabport://open?path=/...` → same, with an explicit `path`
///   query param (more robust against URL-encoding edge cases).
///
/// Unknown URLs are logged and dropped — we never spawn a tab for a
/// URL we can't resolve.
///
/// If the main app isn't up yet (e.g. URLs arrive during the brief
/// launch window before [`open_main_window`] runs), we fall back to
/// opening the main window with the first resolved path. This is rare
/// but keeps the flow robust.
pub fn handle_open_urls(urls: Vec<String>, cx: &mut App) {
    // Resolve each URL to a folder path. Files resolve to their parent
    // dir (so "Open in CrabPort" on a file opens a terminal in the
    // containing folder, matching what users expect from Finder's
    // "New Terminal at Folder" Service).
    let mut paths: Vec<PathBuf> = Vec::new();
    for url in &urls {
        match resolve_url_to_folder(url) {
            Ok(p) => paths.push(p),
            Err(reason) => {
                tracing::warn!("open-url: ignoring URL {:?}: {}", url, reason);
            }
        }
    }
    if paths.is_empty() {
        return;
    }
    // Drive each resolved path onto the main app. If the app entity
    // isn't reachable (start-up race), open the main window with the
    // first path so the user still ends up in the right folder.
    let weak = cx
        .try_global::<MainAppHandle>()
        .and_then(|h| h.weak.clone());
    let Some(weak) = weak else {
        tracing::info!("open-url: MainAppHandle not yet set, opening main window with first path");
        open_main_window_with_path(Some(paths.into_iter().next().unwrap()), cx);
        return;
    };
    let Some(app) = weak.upgrade() else {
        tracing::info!("open-url: main app entity dropped, reopening main window with first path");
        open_main_window_with_path(Some(paths.into_iter().next().unwrap()), cx);
        return;
    };
    // Bring the app to the front so the user sees the new tab —
    // `activate(true)` unhides / focuses, matching Dock-reopen.
    cx.activate(true);
    for path in paths {
        app.update(cx, |app, cx| {
            app.add_tab_with_cwd(Some(path), cx);
        });
    }
}

/// Parse a single URL received via `on_open_urls` and resolve it to a
/// local folder path.
///
/// Returns `Err(reason)` (not an io::Error) so the caller can log a
/// human-readable explanation without pulling in extra error types.
///
/// Public so the binary crate (`main.rs`) can reuse it for argv parsing
/// (the first-launch path of the "Open in CrabPort" entry point).
pub fn resolve_url_to_folder_pub(url: &str) -> Result<PathBuf, String> {
    resolve_url_to_folder(url)
}

fn resolve_url_to_folder(url: &str) -> Result<PathBuf, String> {
    // `file://` URLs: take the path component as-is. `file:///abs/path`
    // → `/abs/path`. We don't use the `url` crate (extra dep) — a hand-
    // rolled parse is fine here because the shape is strict.
    if let Some(rest) = url.strip_prefix("file://") {
        let path = rest;
        return resolve_path_string(path)
            .ok_or_else(|| format!("file:// URL with empty or relative path: {url:?}"));
    }
    // `crabport://` URLs: our own scheme.
    // Two shapes:
    //   crabport:///absolute/path   (path-only, host empty)
    //   crabport://open?path=/...   (host=open, query=path=)
    if let Some(rest) = url.strip_prefix("crabport://") {
        // Shape A: `crabport:///abs/path` — the third `/` means empty
        // host + absolute path. We keep the leading `/` in `rest` so
        // `resolve_path_string` recognises it as absolute.
        if rest.starts_with('/') {
            return resolve_path_string(rest)
                .ok_or_else(|| format!("crabport:// URL with empty path: {url:?}"));
        }
        // Shape B: `crabport://open?path=/...` — host="open",
        // query string starts after `?`.
        if let Some(query_start) = rest.find('?') {
            let query = &rest[query_start + 1..];
            for pair in query.split('&') {
                if let Some(val) = pair.strip_prefix("path=") {
                    // URL-decode the value. Only decode `%XX` hex + `+`
                    // (the two escapes `application:openURLs:` / Finder
                    // emit for paths). Not a full URL decoder — paths
                    // with `%` not followed by two hex digits are left
                    // as-is.
                    let decoded = url_decode(val);
                    return resolve_path_string(&decoded).ok_or_else(|| {
                        format!("crabport://open?path= with invalid path: {url:?}")
                    });
                }
            }
        }
        return Err(format!("unrecognised crabport:// URL shape: {url:?}"));
    }
    Err(format!("unsupported URL scheme: {url:?}"))
}

/// Best-effort URL decoder for the `path=` query value in
/// `crabport://open?path=...`. Decodes `%XX` hex escapes and `+` → space.
/// Leaves invalid `%` sequences untouched instead of erroring so the
/// path is still usable (most paths don't contain literal `%`).
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_digit(bytes[i + 1]);
                let lo = hex_digit(bytes[i + 2]);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolve a path string (taken from a `file://` or `crabport://` URL)
/// to a folder on disk. Files resolve to their parent directory so a
/// user right-clicking a file still gets a terminal in the folder that
/// contains it (matching Finder's "New Terminal at Folder" Service).
///
/// Returns `None` if the path is empty or relative.
fn resolve_path_string(p: &str) -> Option<PathBuf> {
    if p.is_empty() || !p.starts_with('/') {
        return None;
    }
    let path = PathBuf::from(p);
    // If the path is a regular file, cd into its parent folder — that's
    // the conventional behaviour for "Open Terminal Here" on a file.
    // Symlinks / directories are used as-is. We do a single `metadata`
    // call (follows symlinks) so a symlink to a directory resolves to
    // the target directory.
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => path.parent().map(|p| p.to_path_buf()),
        _ => Some(path),
    }
}
