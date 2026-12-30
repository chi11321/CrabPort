//! Shared app context for cross-module access.
//!
//! [`AppCtx`] is the single entry point for all long-lived shared services:
//! the owning `CrabportApp` entity, the global overlay controllers (alert /
//! context-menu / notifications), the tunnel registry, and the shared
//! side-panel / sidebar views. Child modules and layout functions read from
//! a cloned `AppCtx` instead of receiving a long parameter list, which keeps
//! `app.rs` thin.
//!
//! Construction happens once in [`crate::app::CrabportApp::new`]; the context
//! is stored on the app as `pub app_ctx: AppCtx` and cloned freely (every
//! field is either an `Entity` or `Arc`, so clones are cheap).
//!
//! Named `AppCtx` (not `AppContext`) to avoid colliding with GPUI's
//! `AppContext` trait, which provides `cx.new(...)`.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::*;
use gpui_component::resizable::ResizableState;

/// Window-lifetime store of [`ResizableState`] entities for terminal split
/// groups, keyed by `(tab_id, layout_gen, split_path)`.
///
/// Storing these outside GPUI's per-render `use_keyed_state` table keeps
/// user-dragged split divider sizes alive when switching to Home, SFTP, or
/// another terminal tab, while pruning stale `layout_gen`s and closed tabs
/// automatically so memory never leaks.
#[derive(Default)]
pub struct SplitResizeStore {
    states: HashMap<(u64, u64, u64), Entity<ResizableState>>,
}

impl SplitResizeStore {
    /// Return the persisted [`ResizableState`] for `(tab_id, layout_gen, split_path)`,
    /// creating and observing it against `owner_view` if absent.
    pub fn get_or_create(
        &mut self,
        tab_id: u64,
        layout_gen: u64,
        split_path: u64,
        owner_view: EntityId,
        cx: &mut Context<Self>,
    ) -> Entity<ResizableState> {
        let key = (tab_id, layout_gen, split_path);
        if let Some(existing) = self.states.get(&key) {
            return existing.clone();
        }
        let state = cx.new(|_| ResizableState::default());
        cx.observe(&state, move |_, _, cx| {
            gpui::App::notify(cx, owner_view);
        })
        .detach();
        self.states.insert(key, state.clone());
        state
    }

    /// Drop entries from superseded `layout_gen`s for `tab_id`.
    pub fn prune_tab(&mut self, tab_id: u64, live_layout_gen: u64) {
        self.states
            .retain(|&(tid, layout_gen, _), _| tid != tab_id || layout_gen == live_layout_gen);
    }

    /// Drop entries belonging to tabs that no longer exist.
    pub fn prune_closed_tabs<V>(&mut self, live_tabs: &HashMap<u64, V>) {
        self.states.retain(|&(tid, _, _), _| live_tabs.contains_key(&tid));
    }
}

use crate::components::context_menu::ContextMenuController;
use crate::components::dialog::AlertController;
use crate::components::notification::NotificationController;
use crate::components::tooltip::TooltipController;
use crate::layouts::command_palette::CommandView;
use crate::views::history::HistoryView;
use crate::views::panel::history_command_panel::HistoryCommandPanel;
use crate::views::panel::sftp::SftpPanel;
use crate::views::panel::snippets_panel::SnippetsPanel;
use crate::views::panel::tunnels_panel::TunnelsPanel;
use crate::views::sessions::SessionsView;
use crate::views::snippets::SnippetsView;
use crate::views::tunnels::{TunnelRegistry, TunnelsView};

/// Shared, cheaply-clonable bundle of every long-lived service the app owns.
///
/// Every field is a GPUI `Entity` (refcounted handle) or an `Arc`, so cloning
/// this struct is essentially free and safe to hand out to child views /
/// layout functions / async tasks.
#[derive(Clone)]
pub struct AppCtx {
    // -- Global overlay controllers (rendered at app root) --
    /// Global alert dialog host (host-key prompts, delete confirmations).
    pub alert: Entity<AlertController>,
    /// Global right-click context-menu host.
    pub context_menu: Entity<ContextMenuController>,
    /// Global tooltip host (hover tooltips with fade-in/out).
    pub tooltip: Entity<TooltipController>,
    /// Global toast notification host.
    pub notifications: Entity<NotificationController>,
    /// Global SFTP transfer panel host (live jobs + recent history).
    /// Opened from the SFTP toolbar's transfer button or by clicking the
    /// in-flight progress chip; jobs are registered by the surfaces that
    /// start transfers (`SftpTabView`, terminal-tab SFTP callbacks).
    pub transfers: Entity<crate::views::sftp::TransferCenter>,
    /// Global toolbar disk-usage popover (multi-disk breakdown + aggregated sum).
    pub disk_popover: Entity<crate::views::terminal::disk_popover::DiskPopover>,

    // -- Shared data registries --
    /// Central tunnel registry (stopped + running). Single source of truth
    /// for the Tunnels view and panel.
    pub tunnels: Arc<TunnelRegistry>,

    // -- Command palette (overlay rendered at app root) --
    pub command_palette: Entity<CommandView>,

    // -- Right-hand side panels (rendered next to the active terminal) --
    pub sftp_panel: Entity<SftpPanel>,
    pub snippets_panel: Entity<SnippetsPanel>,
    pub history_panel: Entity<HistoryCommandPanel>,
    pub tunnels_panel: Entity<TunnelsPanel>,

    // -- Full-page sidebar views (rendered on the Home tab) --
    pub sessions_view: Entity<SessionsView>,
    pub snippets_view: Entity<SnippetsView>,
    pub tunnels_view: Entity<TunnelsView>,
    pub history_view: Entity<HistoryView>,

    // -- Persisted split-pane resize states (survive tab switches) --
    pub split_resizes: Entity<SplitResizeStore>,
}

impl AppCtx {
    /// Convenience accessor for the notification host, mirroring the helper
    /// methods on `CrabportApp` so call sites can stay terse.
    pub fn notify(
        &self,
        notification: crate::components::notification::Notification,
        cx: &mut App,
    ) {
        self.notifications
            .update(cx, |c, cx| c.show(notification, cx));
    }
}
