use gpui::{AnyView, App, Entity, Render, SharedString};

pub mod ai;
pub mod history_command_panel;
pub mod scaffold;
pub mod sftp;
pub mod snippets_panel;
pub mod tunnels_panel;

/// Contract for any GPUI view that can be mounted as a page in CrabPort's
/// right-hand side panel.
///
/// Implementing [`PanelPane`] lets any `Render + 'static` view declare its
/// stable ID, Lucide tab icon, optional label, sort order, and dynamic
/// availability, then be mounted via [`MountedPanel::mount`] /
/// [`MountedPanel::mount_when`] into [`crate::layouts::panel::render_panel`]
/// without modifying the panel host layout.
pub trait PanelPane: Render + Sized + 'static {
    /// Stable string identifier for this panel (e.g. `"sftp"`, `"history"`,
    /// `"snippets"`, `"tunnels"`, `"ai"`). Used for active-tab selection and
    /// `gpui-animation` transition keys.
    fn panel_id(&self) -> &'static str;

    /// Lucide SVG icon path shown in the panel's segmented tab strip
    /// (e.g. `"icons/folder.svg"`).
    fn panel_icon(&self) -> &'static str;

    /// Optional text label shown next to the icon in the tab strip.
    /// Defaults to empty (icon-only compact tabs).
    fn panel_title(&self) -> SharedString {
        SharedString::default()
    }

    /// Sort priority in the panel tab strip (lower values appear further left).
    /// Built-in panels use 10, 20, 30, 40, 50 so custom panels can slot
    /// cleanly anywhere in between or at the end.
    fn panel_order(&self) -> u32 {
        100
    }

    /// Whether this panel is currently eligible to be shown. Implementations
    /// can inspect their own state or `cx` to hide themselves dynamically.
    fn is_available(&self, _cx: &App) -> bool {
        true
    }
}

/// Type-erased, mountable panel pane built from any `Entity<T: PanelPane>`.
pub struct MountedPanel {
    pub id: &'static str,
    pub icon: &'static str,
    pub title: SharedString,
    pub order: u32,
    pub view: AnyView,
}

impl MountedPanel {
    /// Mount `entity` if its [`PanelPane::is_available`] returns `true`.
    pub fn mount<T: PanelPane>(entity: Entity<T>, cx: &App) -> Option<Self> {
        entity.read_with(cx, |pane, cx| {
            pane.is_available(cx).then(|| Self {
                id: pane.panel_id(),
                icon: pane.panel_icon(),
                title: pane.panel_title(),
                order: pane.panel_order(),
                view: entity.clone().into(),
            })
        })
    }

    /// Mount `entity` only when both `enabled` (e.g. a backend capability flag)
    /// and [`PanelPane::is_available`] are `true`.
    pub fn mount_when<T: PanelPane>(
        entity: Entity<T>,
        enabled: bool,
        cx: &App,
    ) -> Option<Self> {
        if !enabled {
            return None;
        }
        Self::mount(entity, cx)
    }
}

/// Semantic identity of a built-in right-hand panel pane. Stored on the app as
/// a per-tab `panel_active_tab` map so each terminal connection keeps its own
/// selection and the user's last choice survives switches between terminal
/// backends whose mounted pane sets differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PanelKind {
    #[default]
    History,
    Snippets,
    Sftp,
    Tunnels,
    /// AI assistant. Endpoint-scoped (not backend-scoped): shown on any
    /// terminal tab while `config.ai.enabled` is true.
    Ai,
}

impl PanelKind {
    /// The page a tab's panel shows until the user picks one there, per the
    /// `appearance.terminal.panel_page` setting. A page the tab doesn't offer
    /// is clamped by [`crate::layouts::panel::render_panel`] to the first one
    /// it does.
    pub fn from_config(page: crabport_core::config::PanelPage) -> Self {
        match page {
            crabport_core::config::PanelPage::Sftp => Self::Sftp,
            crabport_core::config::PanelPage::Tunnels => Self::Tunnels,
            crabport_core::config::PanelPage::History => Self::History,
            crabport_core::config::PanelPage::Snippets => Self::Snippets,
            crabport_core::config::PanelPage::Ai => Self::Ai,
        }
    }

    /// Stable [`PanelPane::panel_id`] string corresponding to this built-in kind.
    pub const fn as_panel_id(self) -> &'static str {
        match self {
            Self::Sftp => "sftp",
            Self::History => "history",
            Self::Snippets => "snippets",
            Self::Tunnels => "tunnels",
            Self::Ai => "ai",
        }
    }

    /// Resolve a [`PanelPane::panel_id`] back to a built-in [`PanelKind`].
    pub fn from_panel_id(id: &str) -> Option<Self> {
        match id {
            "sftp" => Some(Self::Sftp),
            "history" => Some(Self::History),
            "snippets" => Some(Self::Snippets),
            "tunnels" => Some(Self::Tunnels),
            "ai" => Some(Self::Ai),
            _ => None,
        }
    }
}
