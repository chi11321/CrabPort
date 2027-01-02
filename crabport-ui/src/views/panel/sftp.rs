use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_component::input::InputState;
use gpui_component::{VirtualListScrollHandle, v_virtual_list};
use crabport_core::t;
use rustc_hash::FxHashSet;

use crate::color::*;
use crate::components::context_menu::{ContextMenuItem, ContextMenuState};
use crate::components::dialog::{AlertController, AlertSeverity, AlertState};
use crate::components::drop_zone_overlay::DropZoneOverlay;
use crate::components::input::StyledInput;
use crate::components::list_row::mono_font;
use crate::layouts::toolbar::human_bytes;
use crate::motion::{EASE_OUT, EASE_STANDARD, RADIUS_SM, duration_fast};
use crate::views::panel::scaffold;
use crate::views::sftp::drag::{DragFileItem, collect_drag_items, render_drag_chip};
use crate::views::sftp::pane::{
    SFTP_ROW_HEIGHT, SftpDirTransition, SftpPathHighlight, apply_selection_click, build_entry_rows,
    cmp_remote_listing, join_remote_path, remote_target_path, render_drag_exit_canvas,
    render_scrollbar_overlay, render_selection_bar, render_sftp_mkdir_row, render_sftp_parent_row,
    render_sftp_status_footer, should_defer_multiselect_collapse,
};
use crate::views::sftp::upload_picker_options;

/// Drag payload for SFTP rows being dragged within the app (single or
/// multi-selected). Dropped onto a terminal area to trigger download(s).
#[derive(Clone, Debug)]
pub struct SftpDragValue {
    pub items: Vec<DragFileItem>,
}

impl Render for SftpDragValue {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        render_drag_chip(&self.items)
    }
}

/// SFTP panel view.
///
/// Holds its own `InputState` for the path input bar so the typed text
/// persists across renders. Entries / cwd / navigation callback are pushed
/// in from the active terminal's backend before each render via `set_state`.
pub struct SftpPanel {
    /// Path input state. Lazily initialized on the first `set_state` call
    /// (which receives a `&mut Window` required by `InputState::new`).
    path_input: Option<Entity<InputState>>,
    /// Current working directory, shown as the input's default value.
    cwd: Option<Arc<String>>,
    /// Current directory entries.
    entries: Arc<Vec<crabport_sftp::FileEntry>>,
    /// Navigate callback — invoked with the typed path on Enter.
    on_navigate: Option<Rc<dyn Fn(String, &mut App)>>,
    /// The tab id whose state is currently reflected in the input.
    /// When the active tab changes we force-sync the input to the new
    /// backend's cwd instead of preserving the previous tab's text.
    active_tab_id: Option<u64>,
    /// Global context menu host. Held so the panel can open a right-click
    /// menu on entries ("Enter" for dirs, "Download" for files).
    context_menu: Option<Entity<crate::components::context_menu::ContextMenuController>>,
    /// Global alert dialog host, used for the delete-confirmation prompt.
    alert_controller: Option<Entity<AlertController>>,
    /// Global tooltip host, used for the upload/download/refresh button
    /// hover tooltips.
    tooltip: Option<Entity<crate::components::tooltip::TooltipController>>,
    /// The entry name that triggered the currently-open context menu, if
    /// any. While set, that row stays highlighted in the hover color even
    /// though the mouse has moved to the overlay.
    context_menu_entry: Option<String>,
    /// The entry currently being hovered, if any. Used to drive the hover
    /// background transition (same pattern as SessionsView).
    hovered_entry: Option<String>,
    /// Multi-selection set. Keyed by entry name (unique within the current
    /// cwd listing). `.` and `..` are never added — they're navigation
    /// helpers, not selectable items. Cleared whenever the entries list
    /// changes (e.g. directory navigation) so stale name→path mappings
    /// can't survive a context switch.
    selected: FxHashSet<String>,
    /// Anchor entry name for Shift+click range selection against the rendered
    /// listing order.
    selection_anchor: Option<String>,
    /// Download callback — invoked with `(remote_path, local_path)` for
    /// each entry the user chose to download. Mirrors `on_navigate`'s
    /// signature shape; injected from `content.rs` so this view stays
    /// agnostic of the terminal/backend wiring.
    on_download: Option<Rc<dyn Fn(String, String, &mut App)>>,
    /// Upload callback — invoked with `(local_path, remote_path)` for each
    /// file the user picked. Mirrors `on_download` but with the argument
    /// order swapped to match `view.sftp_upload(local, remote)`.
    on_upload: Option<Rc<dyn Fn(String, String, &mut App)>>,
    /// Delete callback — invoked with the remote path to remove. The
    /// backend stats the path to decide between file/dir removal.
    on_delete: Option<Rc<dyn Fn(String, &mut App)>>,
    /// Rename callback — invoked with `(old_remote_path, new_remote_path)`.
    on_rename: Option<Rc<dyn Fn(String, String, &mut App)>>,
    /// Edit callback — invoked with the remote path to download + open locally.
    on_edit: Option<Rc<dyn Fn(String, &mut App)>>,
    /// Mkdir callback — invoked with the remote path to create.
    on_mkdir: Option<Rc<dyn Fn(String, &mut App)>>,
    /// When `Some`, a small inline rename-prompt overlay is rendered over the
    /// panel. Holds the entry name being renamed (used as the dialog title
    /// and to resolve the old remote path from the current cwd).
    renaming_entry: Option<String>,
    /// `InputState` backing the rename-prompt overlay. Lazily created the
    /// first time the user triggers a rename; reused thereafter.
    rename_input: Option<Entity<InputState>>,
    /// When `Some`, an inline "new folder" input is shown at the top of the
    /// file list. Holds `()` to signal presence; the actual name comes from
    /// `mkdir_input`.
    mkdir_pending: Option<()>,
    /// `InputState` backing the inline mkdir input. Lazily created on the
    /// first "new folder" trigger; reused thereafter.
    mkdir_input: Option<Entity<InputState>>,
    /// Scroll handle for the virtual list. Doubles as the handle for the
    /// custom `Scrollbar::vertical` overlay so the scrollbar style stays
    /// consistent with the rest of the app.
    scroll_handle: VirtualListScrollHandle,
    /// Whether external files are currently being dragged over this panel.
    /// Drives a highlighted drop-zone border so the user knows a drop will
    /// upload.
    drag_over: bool,
    /// Whether hidden files (dotfiles) are shown in the listing.
    show_hidden: bool,
    /// When `Some`, a directory refresh is in flight; cleared as soon as the
    /// backend delivers a fresh `Arc<Vec<FileEntry>>` snapshot (or after a
    /// safety timeout).
    refreshing_since: Option<Instant>,
    /// Monotonic counter incremented on every user-triggered refresh.
    refresh_nonce: u64,
}

impl SftpPanel {
    pub fn new() -> Self {
        Self {
            path_input: None,
            cwd: None,
            entries: Arc::new(Vec::new()),
            on_navigate: None,
            active_tab_id: None,
            context_menu: None,
            alert_controller: None,
            tooltip: None,
            context_menu_entry: None,
            hovered_entry: None,
            selected: FxHashSet::default(),
            selection_anchor: None,
            on_download: None,
            on_upload: None,
            on_delete: None,
            on_rename: None,
            on_edit: None,
            on_mkdir: None,
            renaming_entry: None,
            rename_input: None,
            mkdir_pending: None,
            mkdir_input: None,
            scroll_handle: VirtualListScrollHandle::new(),
            drag_over: false,
            show_hidden: false,
            refreshing_since: None,
            refresh_nonce: 0,
        }
    }

    /// Update the SFTP state from the active terminal's backend.
    /// Called by the content layout each render.
    pub fn set_state(
        &mut self,
        entries: Arc<Vec<crabport_sftp::FileEntry>>,
        cwd: Option<Arc<String>>,
        on_navigate: Option<Rc<dyn Fn(String, &mut App)>>,
        on_download: Option<Rc<dyn Fn(String, String, &mut App)>>,
        on_upload: Option<Rc<dyn Fn(String, String, &mut App)>>,
        on_delete: Option<Rc<dyn Fn(String, &mut App)>>,
        on_rename: Option<Rc<dyn Fn(String, String, &mut App)>>,
        on_edit: Option<Rc<dyn Fn(String, &mut App)>>,
        on_mkdir: Option<Rc<dyn Fn(String, &mut App)>>,
        active_tab_id: u64,
        context_menu: Entity<crate::components::context_menu::ContextMenuController>,
        alert_controller: Entity<AlertController>,
        tooltip: Entity<crate::components::tooltip::TooltipController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Did the active tab change since last render? This is the signal
        // for a context switch (e.g. user opened another SSH connection),
        // and we must force-sync the input to the new backend's cwd —
        // otherwise the input would keep showing the previous tab's path.
        let tab_changed = self.active_tab_id != Some(active_tab_id);

        // Lazily init the InputState now that we have a Window.
        if self.path_input.is_none() {
            let initial = cwd.as_ref().map(|s| s.as_str()).unwrap_or("/").to_string();
            let entity = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(initial)
                    .placeholder("/path/to/dir")
            });
            // Listen for Enter key to submit navigation and release focus.
            cx.subscribe_in(
                &entity,
                window,
                |this, input, event: &gpui_component::input::InputEvent, window, cx| {
                    if let gpui_component::input::InputEvent::PressEnter { .. } = event {
                        let path = input.read(cx).value().to_string();
                        if !path.is_empty() {
                            if let Some(ref cb) = this.on_navigate {
                                let cb = cb.clone();
                                cx.defer(move |cx| cb(path, cx));
                            }
                        }
                        this.release_focus(Some(window), cx);
                    }
                },
            )
            .detach();

            // On blur, discard any in-progress edit and snap the input back
            // to the backend's current cwd. This avoids stale text lingering
            // when the user clicks away mid-edit.
            let blur_handle = entity.read(cx).focus_handle(cx);
            cx.on_blur(&blur_handle, window, move |this, window, cx| {
                if let Some(ref input) = this.path_input {
                    let value = this
                        .cwd
                        .as_ref()
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_else(|| "/".to_string());
                    input.update(cx, |state, cx| {
                        state.set_value(value, window, cx);
                    });
                }
            })
            .detach();

            self.path_input = Some(entity);
            self.cwd = cwd.clone();
            self.active_tab_id = Some(active_tab_id);
            self.context_menu = Some(context_menu);
            self.alert_controller = Some(alert_controller);
            self.tooltip = Some(tooltip);
            self.on_download = on_download;
            self.on_upload = on_upload;
            self.on_delete = on_delete;
            self.on_rename = on_rename;
            self.on_edit = on_edit;
            self.on_mkdir = on_mkdir;
            return;
        }

        // If the backend's cwd changed (e.g. user double-clicked a folder),
        // sync the input to reflect it. Three cases:
        //   1. Tab switched → always overwrite (context switch).
        //   2. Same tab, cwd just arrived (None → Some) → overwrite. This
        //      happens right after connecting when the backend reports its
        //      initial cwd; the `cur == prev` guard below would fail because
        //      `prev` (the old None) serializes to "".
        //   3. Same tab, cwd changed (Some → Some) → only when the input
        //      still shows the previous cwd, so we don't clobber the user's
        //      in-progress edit.
        let cwd_changed = self.cwd.as_ref().map(|s| s.as_str()) != cwd.as_ref().map(|s| s.as_str());
        let cwd_just_arrived = self.cwd.is_none() && cwd.is_some();
        if tab_changed || cwd_changed {
            if let Some(ref input) = self.path_input {
                let should_overwrite = if tab_changed || cwd_just_arrived {
                    true
                } else {
                    let cur = input.read(cx).value().to_string();
                    let prev = self.cwd.as_ref().map(|s| s.as_str()).unwrap_or("");
                    cur == prev
                };
                if should_overwrite {
                    let value = cwd
                        .as_ref()
                        .map(|s| s.as_str().to_string())
                        .unwrap_or_else(|| "/".to_string());
                    input.update(cx, |state, cx| {
                        state.set_value(value, window, cx);
                    });
                }
            }
        }

        self.cwd = cwd;
        // Detect listing changes so we can invalidate the multi-selection:
        // a name-keyed selection can't safely survive navigation or a refresh
        // because the same name may map to a different remote path, or may
        // no longer exist at all. We compare by reference identity first
        // (cheap — `Arc` pointer eq covers the common case where the backend
        // handed us the same snapshot twice) and fall back to a per-name
        // comparison of the entry list.
        let snapshot_updated = !Arc::ptr_eq(&self.entries, &entries);
        let entries_changed = if !snapshot_updated {
            false
        } else {
            let prev = self
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>();
            let next = entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>();
            prev != next
        };
        self.entries = entries;
        if tab_changed
            || snapshot_updated
            || self
                .refreshing_since
                .map(|t| t.elapsed() >= Duration::from_secs(10))
                .unwrap_or(false)
        {
            self.refreshing_since = None;
        }
        self.on_navigate = on_navigate;
        self.on_download = on_download;
        self.on_upload = on_upload;
        self.on_delete = on_delete;
        self.on_rename = on_rename;
        self.on_edit = on_edit;
        self.on_mkdir = on_mkdir;
        self.active_tab_id = Some(active_tab_id);
        self.context_menu = Some(context_menu);
        self.alert_controller = Some(alert_controller);
        self.tooltip = Some(tooltip);
        if tab_changed || entries_changed {
            self.selected.clear();
            self.selection_anchor = None;
            self.renaming_entry = None;
        }
    }

    /// Clear selection, anchor, and context-menu highlight, and release
    /// keyboard focus when a `Window` is available. Called after executing
    /// any operation on an item so focus/selection never lingers.
    fn release_focus(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.selected.clear();
        self.selection_anchor = None;
        self.context_menu_entry = None;
        if let Some(window) = window {
            window.blur(cx);
        }
        cx.notify();
    }

    fn is_refreshing(&self) -> bool {
        self.refreshing_since
            .map(|t| t.elapsed() < Duration::from_secs(10))
            .unwrap_or(false)
    }

    fn trigger_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_nonce = self.refresh_nonce.wrapping_add(1);
        let cwd = self
            .cwd
            .as_deref()
            .map(String::as_str)
            .unwrap_or("/")
            .to_string();
        if let Some(ref cb) = self.on_navigate {
            self.refreshing_since = Some(Instant::now());
            let cb = cb.clone();
            cx.defer(move |cx| cb(cwd, cx));
        }
        cx.notify();
    }

    fn toggle_hidden(&mut self, cx: &mut Context<Self>) {
        self.show_hidden = !self.show_hidden;
        self.selected.clear();
        self.selection_anchor = None;
        cx.notify();
    }

    /// Begin renaming `entry_name`: stash the name, (re)seed the inline
    /// rename `InputState` with the current name, and focus it. Called from
    /// the context-menu callback, which receives a `&mut Window`.
    fn start_rename(&mut self, entry_name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming_entry = Some(entry_name.clone());
        // Lazily create the InputState the first time.
        if self.rename_input.is_none() {
            let entity = cx.new(|cx| {
                let state = InputState::new(window, cx).placeholder("new name");
                state.focus(window, cx);
                state
            });
            // Submit on Enter, cancel on Escape.
            cx.subscribe_in(
                &entity,
                window,
                |this, _input, event: &gpui_component::input::InputEvent, window, cx| {
                    if let gpui_component::input::InputEvent::PressEnter { .. } = event {
                        this.commit_rename(Some(window), cx);
                    }
                },
            )
            .detach();
            // Cancel on blur — the user clicked away.
            let blur_handle = entity.read(cx).focus_handle(cx);
            cx.on_blur(&blur_handle, window, |this, _window, cx| {
                if this.renaming_entry.is_some() {
                    this.cancel_rename(cx);
                }
            })
            .detach();
            self.rename_input = Some(entity);
        }
        // Seed the input with the entry's current name.
        if let Some(ref input) = self.rename_input {
            input.update(cx, |state, cx| {
                state.set_value(entry_name, window, cx);
                state.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Commit the rename: read the new name from `rename_input`, join it
    /// onto the current cwd to form the new remote path, invoke `on_rename`,
    /// and close the overlay.
    fn commit_rename(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let new_name = self.rename_input.as_ref().and_then(|input| {
            let v = input.read(cx).value().to_string();
            if v.is_empty() { None } else { Some(v) }
        });
        let Some(new_name) = new_name else {
            return;
        };
        let Some(entry_name) = self.renaming_entry.take() else {
            return;
        };
        // If the name hasn't changed, don't send a rename request — just
        // close the inline editor and release focus.
        if new_name == entry_name {
            self.release_focus(window, cx);
            return;
        }
        let cwd_str = self
            .cwd
            .as_ref()
            .map(|s| s.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        let old_path = join_remote_path(&cwd_str, &entry_name);
        let new_path = join_remote_path(&cwd_str, &new_name);
        if let Some(ref cb) = self.on_rename {
            let cb = cb.clone();
            let old = old_path.clone();
            let new = new_path.clone();
            cx.defer(move |cx| cb(old, new, cx));
        }
        self.release_focus(window, cx);
    }

    /// Abort the rename overlay without invoking the callback.
    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        self.renaming_entry = None;
        self.release_focus(None, cx);
    }

    // --- "New folder" inline input flow ---

    /// Begin the "new folder" flow: open an inline input at the top of the
    /// file list, pre-seeded with "New Folder". The user edits the name +
    /// presses Enter to commit, or clicks away / presses Escape to cancel.
    fn start_make_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mkdir_pending = Some(());
        if self.mkdir_input.is_none() {
            let entity = cx.new(|cx| {
                let state = InputState::new(window, cx).placeholder("folder name");
                state.focus(window, cx);
                state
            });
            cx.subscribe_in(
                &entity,
                window,
                |this, _input, event: &gpui_component::input::InputEvent, window, cx| {
                    if let gpui_component::input::InputEvent::PressEnter { .. } = event {
                        this.commit_make_folder(Some(window), cx);
                    }
                },
            )
            .detach();
            let blur_handle = entity.read(cx).focus_handle(cx);
            cx.on_blur(&blur_handle, window, move |this, _window, cx| {
                if this.mkdir_pending.is_some() {
                    this.cancel_make_folder(cx);
                }
            })
            .detach();
            self.mkdir_input = Some(entity);
        }
        if let Some(ref input) = self.mkdir_input {
            input.update(cx, |state, cx| {
                state.set_value("New Folder", window, cx);
                state.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Commit the mkdir: read the new name from `mkdir_input`, invoke
    /// `on_mkdir` with the joined remote path, and close the inline input.
    fn commit_make_folder(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let name = self.mkdir_input.as_ref().and_then(|input| {
            let v = input.read(cx).value().to_string();
            if v.trim().is_empty() { None } else { Some(v) }
        });
        let Some(name) = name else {
            self.cancel_make_folder(cx);
            if let Some(window) = window {
                window.blur(cx);
            }
            return;
        };
        self.mkdir_pending = None;
        let cwd_str = self
            .cwd
            .as_ref()
            .map(|s| s.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        let remote_path = if cwd_str.ends_with('/') {
            format!("{}{}", cwd_str, name)
        } else {
            format!("{}/{}", cwd_str, name)
        };
        if let Some(ref cb) = self.on_mkdir {
            let cb = cb.clone();
            let path = remote_path.clone();
            cx.defer(move |cx| cb(path, cx));
        }
        self.release_focus(window, cx);
    }

    /// Abort the mkdir flow without creating anything.
    fn cancel_make_folder(&mut self, cx: &mut Context<Self>) {
        self.mkdir_pending = None;
        self.release_focus(None, cx);
    }
}

impl Render for SftpPanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let show_hidden = self.show_hidden;
        let visible_entries: Vec<crabport_sftp::FileEntry> = self
            .entries
            .iter()
            .filter(|e| {
                e.name != "."
                    && e.name != ".."
                    && (show_hidden || !e.name.starts_with('.'))
            })
            .cloned()
            .collect();
        let entry_count = visible_entries.len();
        // Sort entries alphabetically (`.`/`..` first), prepend the `..`
        // parent row, and precompute uniform 28px row sizes for the virtual list.
        let (all_entries, item_sizes) = build_entry_rows(visible_entries, cmp_remote_listing);
        const SFTP_ROW_H: f32 = SFTP_ROW_HEIGHT;
        let selected_count = self.selected.len();
        let is_refreshing = self.is_refreshing();
        let refresh_nonce = self.refresh_nonce;

        let path_input = self.path_input.clone();
        let entity = _cx.entity().downgrade();

        // The inline rename InputState is created in `start_rename` (which has
        // a `&mut Window`). Here we just clone the Entity so row closures can
        // render it in place of the label when `renaming_entry` matches.
        let renaming_entry = self.renaming_entry.clone();
        let rename_input = self.rename_input.clone();

        // If the global context menu is no longer active, clear the
        // "menu-triggering entry" highlight.
        let menu_active = self
            .context_menu
            .as_ref()
            .map(|cm| cm.read_with(_cx, |c, _| c.is_active()))
            .unwrap_or(false);
        if !menu_active {
            self.context_menu_entry = None;
        }

        let scroll_handle = self.scroll_handle.clone();

        // Clone the action-button callbacks out of `self` so the button
        // row closures (built below) can capture them by move. The virtual
        // list's render closure reads `self` directly via its `&mut SftpPanel`
        // argument, so it doesn't need these snapshots.
        let cwd = self.cwd.clone();
        let on_navigate = self.on_navigate.clone();
        let on_download = self.on_download.clone();
        let tooltip_ctrl = self.tooltip.clone();
        let on_upload = self.on_upload.clone();
        let on_upload_for_drop = on_upload.clone();
        let cwd_for_drop = cwd.clone();
        let drag_over = self.drag_over
            && _cx.has_active_drag()
            && !crabport_file_drag::is_external_drag_active();
        let entity_for_drop = _cx.entity().downgrade();
        let entity_for_list = entity_for_drop.clone();

        div()
            .h_full()
            .w_full()
            .min_h_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .relative()
            .when_some(path_input, |el, input| {
                let cwd_str = cwd.as_deref().map(String::as_str).unwrap_or("/");
                let refresh_btn = on_navigate.is_some().then(|| {
                    let entity_refresh = entity.clone();
                    scaffold::panel_refresh_button(
                        "sftp-panel-refresh-btn".into(),
                        24.0,
                        true,
                        is_refreshing,
                        refresh_nonce,
                        "sftp.refresh",
                        tooltip_ctrl.clone(),
                        move |_e, _w, cx| {
                            let _ = entity_refresh.update(cx, |view, cx| {
                                view.trigger_refresh(cx);
                            });
                        },
                    )
                    .into_any_element()
                });
                let upload_btn = on_upload.clone().map(|cb| {
                    let entity = entity.clone();
                    let cwd = cwd.clone();
                    scaffold::panel_icon_button(
                        "sftp-panel-upload-btn".into(),
                        24.0,
                        true,
                        "icons/upload.svg",
                        "sftp.upload",
                        tooltip_ctrl.clone(),
                        move |_e, _w, cx| {
                            trigger_upload(entity.clone(), Some(&cb), cwd.as_ref(), cx);
                        },
                    )
                    .into_any_element()
                });

                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .px_2()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(border()))
                        .child(SftpPathHighlight::new(
                            "sftp-panel-path-flash",
                            cwd_str.to_string(),
                            div()
                                .w_full()
                                .child(
                                    StyledInput::new("sftp-path", input).xsmall().prefix(
                                        svg()
                                            .path("icons/folder.svg")
                                            .size(px(12.0))
                                            .text_color(rgb(term_blue())),
                                    ),
                                )
                                .into_any_element(),
                        ))
                        .when_some(refresh_btn, |el, b| el.child(b))
                        .when_some(upload_btn, |el, b| el.child(b))
                        // Ellipsis overflow menu: download / new folder / etc.
                        .child(render_panel_ellipsis_button(
                            _cx.entity().downgrade(),
                            self.context_menu.clone(),
                            tooltip_ctrl.clone(),
                            on_upload.clone(),
                            on_download.clone(),
                            on_navigate.clone(),
                            self.on_mkdir.clone(),
                            cwd.clone(),
                            entity.clone(),
                        )),
                )
            })
            // Pinned parent-directory (`..`) row fixed above the scrolling list.
            .when_some(on_navigate.clone(), |el, cb| {
                let cwd_str = cwd.as_deref().map(String::as_str).unwrap_or("/");
                let can_go_up = cwd_str != "/" && !cwd_str.is_empty();
                let parent = remote_target_path(cwd_str, "..");
                el.child(render_sftp_parent_row(
                    "sftp-panel-parent-row",
                    cwd_str.to_string(),
                    can_go_up,
                    move |_w, cx| {
                        if can_go_up {
                            cb(parent.clone(), cx);
                        }
                    },
                ))
            })
            // Inline "new folder" input — shown above the list when the
            // user has triggered "new folder" from the ellipsis menu.
            .when(self.mkdir_pending.is_some(), |el| {
                el.when_some(self.mkdir_input.clone(), |el, input| {
                    el.child(render_sftp_mkdir_row("sftp-panel-mkdir".into(), input))
                })
            })
            .child(
                // List + scrollbar. The scrollbar is a pure overlay —
                // absolutely positioned on top of the list's right edge,
                // not reserving any layout width. The track is transparent
                // and the thumb only appears on hover, so row content can
                // use the full width.
                //
                // This container is also the drop target for external file
                // drag-in uploads: `on_drop::<ExternalPaths>` fires when the
                // user drops OS files onto the list, and `on_drag_move` tracks
                // whether the cursor is inside the list bounds to drive the
                // `DropZoneOverlay`.
                div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .px_1p5()
                    .py_1()
                    .overflow_hidden()
                    // Drop zone for external file drag-in uploads.
                    .when(on_upload.is_some(), |el| {
                        el.on_drop::<ExternalPaths>(move |paths, _w, cx| {
                            let on_upload = on_upload_for_drop.clone();
                            let cwd = cwd_for_drop.clone();
                            let entity = entity_for_drop.clone();
                            let _ = entity.update(cx, |view, cx| {
                                if view.drag_over {
                                    view.drag_over = false;
                                    cx.notify();
                                }
                            });
                            if crabport_file_drag::is_external_drag_active() {
                                return;
                            }
                            if let Some(cwd) = cwd {
                                let cwd_str = cwd.as_str().to_string();
                                for local in paths.paths() {
                                    let name = local
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| local.to_string_lossy().into_owned());
                                    let remote = join_remote_path(&cwd_str, &name);
                                    if let Some(ref cb) = on_upload {
                                        cb(local.to_string_lossy().into_owned(), remote, cx);
                                    }
                                }
                            }
                        })
                    })
                    // Track external drag-over for the drop-zone overlay.
                    // `on_drag_move` fires for all move events while an
                    // `ExternalPaths` drag is active (even outside this
                    // element), so we can toggle `drag_over` based on
                    // whether the cursor is inside the list bounds.
                    .on_drag_move::<ExternalPaths>({
                        let entity = entity_for_list.clone();
                        move |e, _w, cx| {
                            let _ = entity.update(cx, |view, cx| {
                                let should = !crabport_file_drag::is_external_drag_active()
                                    && e.bounds.contains(&e.event.position);
                                if view.drag_over != should {
                                    view.drag_over = should;
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .child(SftpDirTransition::new(
                        "sftp-panel-dir-nav",
                        cwd.as_deref().map(String::as_str).unwrap_or("/").to_string(),
                        v_virtual_list(
                            _cx.entity(),
                            "sftp-entries",
                            item_sizes.clone(),
                            move |this, range, _window, cx| {
                                let all_entries = &all_entries;
                                range
                                    .map(|i| {
                                        let entry = &all_entries[i];
                                        let name = entry.name.clone();
                                        let is_dir = entry.is_dir;
                                        let is_parent = name == "..";
                                        let is_hidden = !is_parent && name.starts_with('.');
                                        let entry_size = entry.size;
                                        let size_label = (!is_dir && !is_parent)
                                            .then(|| entry_size.map(format_compact_size))
                                            .flatten();

                                        // Build target path for navigation
                                        let cwd_ref = this.cwd.as_ref().map(|s| s.as_str()).unwrap_or("/");
                                        let target_path = remote_target_path(cwd_ref, &name);

                                        let on_navigate = this.on_navigate.clone();
                                        let on_download = this.on_download.clone();
                                        let on_delete = this.on_delete.clone();
                                        let on_rename = this.on_rename.clone();
                                        let on_edit = this.on_edit.clone();
                                        let context_menu = this.context_menu.clone();
                                        let alert_controller = this.alert_controller.clone();
                                        let entity = cx.entity().downgrade();
                                        let is_hovered = this.hovered_entry.as_deref() == Some(name.as_str());
                                        let force_highlight =
                                            this.context_menu_entry.as_deref() == Some(name.as_str());
                                        let is_selected = this.selected.contains(name.as_str()) && name != "..";
                                        let is_highlighted = is_hovered || force_highlight;
                                        // Is this row currently being renamed inline?
                                        let is_renaming = renaming_entry.as_deref() == Some(name.as_str());
                                        let row_rename_input = rename_input.clone();
                                        let row_id = ElementId::Name(format!("sftp-{i}").into());
                                        let row_id_for_transition = row_id.clone();
                                        // Whether this row can be dragged (start a
                                        // drag-out-to-download). `.` and `..` are
                                        // navigation helpers, not real entries.
                                        let draggable = name != "." && name != "..";
                                        let drag_items = if draggable {
                                            collect_drag_items(
                                                &name,
                                                is_dir,
                                                entry_size,
                                                entry.modified,
                                                target_path.clone(),
                                                all_entries,
                                                &this.selected,
                                                |entry_name| {
                                                    remote_target_path(cwd_ref, entry_name)
                                                },
                                            )
                                        } else {
                                            Vec::new()
                                        };

                                        div()
                                            .id(row_id.clone())
                                            .h(px(SFTP_ROW_H))
                                            .w_full()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .px_2()
                                            .rounded(RADIUS_SM)
                                            .cursor_pointer()
                                            // Allow dragging real entries to
                                            // initiate a drag-out download (single
                                            // or multi-selected).
                                            .when(draggable, |el| {
                                                el.on_drag(
                                                    SftpDragValue {
                                                        items: drag_items.clone(),
                                                    },
                                                    |drag_value, _offset, _w, cx| {
                                                        cx.new(|_| drag_value.clone())
                                                    },
                                                )
                                            })
                                            // Left-click drives both navigation (double-click on
                                            // a dir) and multi-selection (cmd/ctrl-click on
                                            // any selectable row). `.` and `..` are excluded
                                            // from selection because they're navigation
                                            // helpers, not real entries.
                                            .on_mouse_down(MouseButton::Left, {
                                                let name = name.clone();
                                                let is_dir = is_dir;
                                                let on_navigate = on_navigate.clone();
                                                let on_edit = on_edit.clone();
                                                let target = target_path.clone();
                                                let entity = entity.clone();
                                                let rendered_entries = all_entries.clone();
                                                move |event, w, cx| {
                                                    // Double-click on a directory still
                                                    // navigates regardless of modifiers.
                                                    if is_dir && event.click_count == 2 {
                                                        if let Some(ref cb) = on_navigate {
                                                            cb(target.clone(), cx);
                                                        }
                                                        let _ = entity.update(cx, |view, cx| {
                                                            view.release_focus(Some(w), cx);
                                                        });
                                                        return;
                                                    }
                                                    // Double-click on a file opens it in
                                                    // the local editor.
                                                    if !is_dir && event.click_count == 2 && name != ".." && name != "." {
                                                        if let Some(ref cb) = on_edit {
                                                            cb(target.clone(), cx);
                                                        }
                                                        let _ = entity.update(cx, |view, cx| {
                                                            view.release_focus(Some(w), cx);
                                                        });
                                                        return;
                                                    }
                                                    if name == ".." || name == "." {
                                                        return;
                                                    }
                                                    let _ = entity.update(cx, |view, cx| {
                                                        if should_defer_multiselect_collapse(
                                                            &view.selected,
                                                            &name,
                                                            event.modifiers.shift,
                                                            event.modifiers.secondary(cx),
                                                        ) {
                                                            return;
                                                        }
                                                        apply_selection_click(
                                                            &mut view.selected,
                                                            &mut view.selection_anchor,
                                                            &rendered_entries,
                                                            &name,
                                                            event.modifiers.shift,
                                                            event.modifiers.secondary(cx),
                                                        );
                                                        cx.notify();
                                                    });
                                                }
                                            })
                                            .on_click({
                                                let name = name.clone();
                                                let entity = entity.clone();
                                                move |event, _w, cx| {
                                                    if name == ".."
                                                        || name == "."
                                                        || event.modifiers().shift
                                                        || event.modifiers().secondary(cx)
                                                    {
                                                        return;
                                                    }
                                                    let _ = entity.update(cx, |view, cx| {
                                                        if view.selected.len() > 1
                                                            && view.selected.contains(name.as_str())
                                                        {
                                                            view.selected.clear();
                                                            view.selected.insert(name.clone());
                                                            view.selection_anchor = Some(name.clone());
                                                            cx.notify();
                                                        }
                                                    });
                                                }
                                            })
                                            .on_mouse_down(MouseButton::Right, {
                                                let name = name.clone();
                                                let target_path = target_path.clone();
                                                let on_navigate = on_navigate.clone();
                                                let on_download = on_download.clone();
                                                let on_delete = on_delete.clone();
                                                let on_rename = on_rename.clone();
                                                let on_edit = on_edit.clone();
                                                let entity = entity.clone();
                                                let alert_controller = alert_controller.clone();
                                                move |event, _w, cx| {
                                                    let Some(ref cm) = context_menu else {
                                                        return;
                                                    };
                                                    // Decide which entries this menu acts on.
                                                    // If the right-clicked row is already part
                                                    // of the multi-selection, the menu applies
                                                    // to the whole selection; otherwise the
                                                    // selection snaps to just this row (the
                                                    // standard Finder/Explorer behaviour).
                                                    let pos = event.position;
                                                    let menu_entries = entity
                                                        .update(cx, |view, cx| -> Vec<(String, bool, String)> {
                                                            if !view.selected.contains(name.as_str()) {
                                                                view.selected.clear();
                                                                if name != ".." && name != "." {
                                                                    view.selected.insert(name.clone());
                                                                    view.selection_anchor = Some(name.clone());
                                                                } else {
                                                                    view.selection_anchor = None;
                                                                }
                                                            }
                                                            // Mark this entry as the menu-
                                                            // triggering entry so it keeps the
                                                            // hover background.
                                                            view.context_menu_entry = Some(name.clone());
                                                            cx.notify();
                                                            // Build the list of (name, is_dir,
                                                            // remote_path) the menu will act
                                                            // on. We resolve from the current
                                                            // listing so the paths are fresh.
                                                            let cwd_str = view
                                                                .cwd
                                                                .as_ref()
                                                                .map(|s| s.as_str())
                                                                .unwrap_or("/");
                                                            view.entries
                                                                .iter()
                                                                .filter(|e| {
                                                                    e.name != "."
                                                                        && e.name != ".."
                                                                        && view.selected.contains(e.name.as_str())
                                                                })
                                                                .map(|e| {
                                                                    let p = join_remote_path(cwd_str, &e.name);
                                                                    (e.name.clone(), e.is_dir, p)
                                                                })
                                                                .collect()
                                                        })
                                                        .unwrap_or_default();

                                                    // Build the menu items. The rules:
                                                    //   - A single directory selected → prepend "Enter"
                                                    //     (navigate into it).
                                                    //   - One or more selectable entries → "Download"
                                                    //     (or "Download (N)" for multi-select).
                                                    //   - Right-click on `..` with no selection →
                                                    //     just "Enter" to navigate to parent.
                                                    let mut items: Vec<ContextMenuItem> = Vec::new();

                                                    // "Enter" (navigate) — only when exactly one
                                                    // directory is selected.
                                                    if menu_entries.len() == 1 && menu_entries[0].1 {
                                                        let target = menu_entries[0].2.clone();
                                                        let on_navigate = on_navigate.clone();
                                                        let entity_for_clear = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.enter").to_string(),
                                                            move |w, cx| {
                                                                if let Some(ref cb) = on_navigate {
                                                                    cb(target.clone(), cx);
                                                                }
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_focus(Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // "Open in Editor" — only for a single selected
                                                    // file (directories aren't editable this way).
                                                    if menu_entries.len() == 1 && !menu_entries[0].1 && on_edit.is_some() {
                                                        let remote_path = menu_entries[0].2.clone();
                                                        let on_edit = on_edit.clone();
                                                        let entity_for_clear = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.edit").to_string(),
                                                            move |w, cx| {
                                                                if let Some(ref cb) = on_edit {
                                                                    cb(remote_path.clone(), cx);
                                                                }
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_focus(Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // "Download" — available whenever there's at
                                                    // least one selectable entry.
                                                    if !menu_entries.is_empty() {
                                                        let count = menu_entries.len();
                                                        let label = if count == 1 {
                                                            t!("sftp.download").to_string()
                                                        } else {
                                                            t!("sftp.download_n", count = count).to_string()
                                                        };
                                                        let to_download = menu_entries.clone();
                                                        let on_download = on_download.clone();
                                                        let entity_for_clear = entity.clone();
                                                        items.push(ContextMenuItem::new(label, move |w, cx| {
                                                            if to_download.is_empty() {
                                                                return;
                                                            }
                                                            let _ = entity_for_clear.update(cx, |view, cx| {
                                                                view.release_focus(Some(w), cx);
                                                            });
                                                            trigger_batch_download(
                                                                to_download.clone(),
                                                                on_download.as_ref(),
                                                                cx,
                                                            );
                                                        }));
                                                    }

                                                    // "Rename" — only for a single selected entry
                                                    // (file or dir) that isn't `..`.
                                                    if menu_entries.len() == 1 && name != ".." && on_rename.is_some() {
                                                        let entry_name = menu_entries[0].0.clone();
                                                        let entity_for_rename = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.rename").to_string(),
                                                            move |_w, cx| {
                                                                let _ = entity_for_rename.update(cx, |view, cx| {
                                                                    view.start_rename(entry_name.clone(), _w, cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Fallback: right-click on `..` (or `.`)
                                                    // with no selectable entries — offer
                                                    // navigation only.
                                                    if items.is_empty() {
                                                        let target = target_path.clone();
                                                        let on_navigate = on_navigate.clone();
                                                        let entity_for_clear = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.enter").to_string(),
                                                            move |w, cx| {
                                                                if let Some(ref cb) = on_navigate {
                                                                    cb(target.clone(), cx);
                                                                }
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_focus(Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }
                                                    // Add a "Delete" item for everything
                                                    // except the ".." parent-navigation entry
                                                    // (supports deleting multi-selections).
                                                    if !menu_entries.is_empty() && name != ".." {
                                                        let to_delete = menu_entries.clone();
                                                        items.push(
                                                            ContextMenuItem::new(t!("sftp.delete").to_string(), {
                                                                let alert_controller = alert_controller.clone();
                                                                let on_delete = on_delete.clone();
                                                                let entity_for_clear = entity.clone();
                                                                move |_w, cx| {
                                                                    let Some(ref ac) = alert_controller else {
                                                                        return;
                                                                    };
                                                                    let to_delete = to_delete.clone();
                                                                    let on_delete = on_delete.clone();
                                                                    let entity_for_clear = entity_for_clear.clone();
                                                                    let prompt_target = if to_delete.len() == 1 {
                                                                        to_delete[0].0.clone()
                                                                    } else {
                                                                        format!("{} ({})", to_delete[0].0, to_delete.len())
                                                                    };
                                                                    ac.update(cx, |c, cx| {
                                                                        c.show(
                                                                            AlertState {
                                                                                severity: AlertSeverity::Danger,
                                                                                title: t!("sftp.delete_title")
                                                                                    .to_string()
                                                                                    .into(),
                                                                                description: Some(
                                                                                    t!(
                                                                                        "sftp.delete_prompt",
                                                                                        name = prompt_target.as_str()
                                                                                    )
                                                                                    .to_string()
                                                                                    .into(),
                                                                                ),
                                                                                confirm_label: t!(
                                                                                    "sftp.delete_confirm"
                                                                                )
                                                                                .to_string()
                                                                                .into(),
                                                                                cancel_label: t!(
                                                                                    "terminal.host_key_cancel"
                                                                                )
                                                                                .to_string()
                                                                                .into(),
                                                                                on_confirm: Some(Rc::new(
                                                                                    move |w, cx| {
                                                                                        if let Some(ref cb) =
                                                                                            on_delete
                                                                                        {
                                                                                            for (_, _, remote_path) in &to_delete {
                                                                                                cb(
                                                                                                    remote_path.clone(),
                                                                                                    cx,
                                                                                                );
                                                                                            }
                                                                                        }
                                                                                        let _ = entity_for_clear
                                                                                            .update(
                                                                                                cx,
                                                                                                |view, cx| {
                                                                                                    view.release_focus(Some(w), cx);
                                                                                                },
                                                                                            );
                                                                                    },
                                                                                )),
                                                                                ..AlertState::default()
                                                                            },
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            })
                                                            .danger(true),
                                                        );
                                                    }
                                                    cm.update(cx, |c, cx| {
                                                        c.show(
                                                            ContextMenuState {
                                                                position: pos,
                                                                items,
                                                                ..ContextMenuState::default()
                                                            },
                                                            cx,
                                                        );
                                                    });
                                                }
                                            })
                                            // Smooth hover / selection transition with
                                            // crisp hairline accent border on selection.
                                            .border_1()
                                            .border_color(rgba(0x00000000))
                                            .with_transition(row_id_for_transition)
                                            .on_hover({
                                                let name = name.clone();
                                                move |hovered, _w, cx| {
                                                    let _ = entity.update(cx, |view, cx| {
                                                        if *hovered {
                                                            view.hovered_entry = Some(name.clone());
                                                        } else if view.hovered_entry.as_deref()
                                                            == Some(name.as_str())
                                                        {
                                                            view.hovered_entry = None;
                                                        }
                                                        cx.notify();
                                                    });
                                                }
                                            })
                                            // Hover / selection / context-menu highlight.
                                            .transition_when_else(
                                                is_highlighted || is_selected,
                                                duration_fast(),
                                                EASE_OUT,
                                                move |el| {
                                                    if is_selected && is_highlighted {
                                                        el.bg(rgba((term_blue() << 8) | 0x42))
                                                            .border_color(rgba(
                                                                (term_blue() << 8) | 0x6E,
                                                            ))
                                                    } else if is_selected {
                                                        el.bg(rgba((term_blue() << 8) | 0x30))
                                                            .border_color(rgba(
                                                                (term_blue() << 8) | 0x52,
                                                            ))
                                                    } else {
                                                        el.bg(rgb(surface_hover()))
                                                            .border_color(rgba(0x00000000))
                                                    }
                                                },
                                                |el| {
                                                    el.bg(rgba((surface_hover() << 8) | 0x00))
                                                        .border_color(rgba(0x00000000))
                                                },
                                            )
                                            // Selected rows get an animated blue accent pill
                                            // on the left edge.
                                            .relative()
                                            .child(render_selection_bar(
                                                format!("sftp-bar-{i}"),
                                                is_selected,
                                            ))
                                            .child(if is_parent {
                                                svg()
                                                    .path("icons/arrow-left.svg")
                                                    .size(px(14.0))
                                                    .flex_shrink_0()
                                                    .text_color(rgb(if is_selected {
                                                        term_blue()
                                                    } else {
                                                        text_muted()
                                                    }))
                                                    .into_any_element()
                                            } else {
                                                crate::icons::color_icon(
                                                    crate::icons::file_type_icon(&name, is_dir),
                                                    px(16.0),
                                                )
                                                .when(is_hidden && !is_selected, |el| {
                                                    el.opacity(0.6)
                                                })
                                                .into_any_element()
                                            })
                                            // Inline rename editor or filename + right-side metadata.
                                            .when_some(
                                                if is_renaming { row_rename_input } else { None },
                                                |el, input| {
                                                    el.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .child(
                                                                StyledInput::new(
                                                                    format!("sftp-rename-{i}"),
                                                                    input,
                                                                )
                                                                .xsmall(),
                                                            ),
                                                    )
                                                },
                                            )
                                            .when(!is_renaming, |el| {
                                                el.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .when(is_selected, |el| {
                                                            el.font_weight(FontWeight::MEDIUM)
                                                        })
                                                        .text_color(rgb(if is_selected {
                                                            text_primary()
                                                        } else if is_parent || is_hidden {
                                                            text_muted()
                                                        } else {
                                                            text_primary()
                                                        }))
                                                        .whitespace_nowrap()
                                                        .overflow_hidden()
                                                        .text_ellipsis()
                                                        .child(name.clone()),
                                                )
                                                .when_some(size_label, |el, size_str| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .font_family(mono_font())
                                                            .text_xs()
                                                            .text_color(rgb(text_muted()))
                                                            .opacity(0.75)
                                                            .child(size_str),
                                                    )
                                                })
                                                .when(is_dir && !is_parent, |el| {
                                                    el.child(
                                                        svg()
                                                            .path("icons/chevron-right.svg")
                                                            .size(px(11.0))
                                                            .flex_shrink_0()
                                                            .text_color(rgb(if is_selected {
                                                                term_blue()
                                                            } else {
                                                                text_muted()
                                                            }))
                                                            .opacity(
                                                                if is_selected || is_highlighted {
                                                                    0.9
                                                                } else {
                                                                    0.35
                                                                },
                                                            ),
                                                    )
                                                })
                                            })
                                    })
                                    .collect::<Vec<_>>()
                            },
                        )
                        .track_scroll(&scroll_handle)
                        .into_any_element(),
                    ))
                    .child(render_scrollbar_overlay(
                        "sftp-panel-scrollbar",
                        &scroll_handle,
                    ))
                    // Drop-zone overlay: shows a translucent hint with icon
                    // when external files are dragged over the list. Fades
                    // in/out with an eased transition.
                    .child(
                        DropZoneOverlay::new(drag_over)
                            .hint(t!("sftp.drop_upload_hint").to_string())
                            .id("sftp-panel-drop-overlay"),
                    )
                    // Zero-size canvas that registers a window-level
                    // `FileDropEvent` listener during paint. When the OS
                    // reports the drag has left the window entirely
                    // (`Exited`), we clear `drag_over` so the overlay
                    // doesn’t get stuck in the visible state — `on_drag_move`
                    // can’t catch this because `Exited` is not a `MouseMoveEvent`.
                    .child({
                        let entity = entity_for_list.clone();
                        render_drag_exit_canvas(move |cx| {
                            let _ = entity.update(cx, |view, cx| {
                                if view.drag_over {
                                    view.drag_over = false;
                                    cx.notify();
                                }
                            });
                        })
                    })
            )
            // Compact Ghostty-style status footer showing entry & selection count.
            .child(render_sftp_status_footer(
                "sftp-panel-footer",
                entry_count,
                selected_count,
            ))
    }
}

/// Format a byte count into a compact monospace size readout (`420 B`, `4.2 KB`,
/// `1.8 MB`).
fn format_compact_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        let (v, unit) = human_bytes(bytes);
        if v >= 100.0 {
            format!("{v:.0} {unit}")
        } else {
            format!("{v:.1} {unit}")
        }
    }
}

// ---------------------------------------------------------------------------
// Batch download orchestration
// ---------------------------------------------------------------------------

/// Drive a batch SFTP download.
///
/// `entries` is a list of `(name, is_dir, remote_path)` tuples representing
/// the items the user wants to fetch. A single native folder-picker is shown
/// (so the user isn't prompted once per file); once a destination is chosen,
/// each entry is downloaded into it via the `on_download` callback, which
/// routes to the active terminal's backend (`SshBackend::sftp_download`).
///
/// The backend already dispatches between single-file and directory downloads
/// internally (via `stat`), so we don't need to branch on `is_dir` here — it's
/// only carried along for potential future per-item UI (e.g. a transfer
/// queue).
///
/// Cancellation is silent: if the user dismisses the picker, nothing is
/// downloaded and no error is surfaced.
fn trigger_batch_download(
    entries: Vec<(String, bool, String)>,
    on_download: Option<&Rc<dyn Fn(String, String, &mut App)>>,
    cx: &mut App,
) {
    let Some(on_download) = on_download else {
        return;
    };
    let on_download = on_download.clone();

    // Show a single folder picker for the whole batch. We pick directories
    // only (not files) because we're choosing a destination folder, and we
    // disable multi-select since one destination is enough.
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(t!("sftp.download_prompt").to_string().into()),
    });

    cx.spawn(async move |cx| {
        // `oneshot::Receiver` is itself a `Future` — awaiting it yields
        // `Result<T, Canceled>`, where `T` is the platform's
        // `Result<Option<Vec<PathBuf>>>` (outer = platform error, inner =
        // user cancellation as `None`).
        let picked = match rx.await {
            Ok(Ok(Some(mut paths))) => paths.pop(),
            Ok(Ok(None)) => {
                tracing::info!("SFTP download: user cancelled folder picker");
                None
            }
            Ok(Err(e)) => {
                tracing::warn!("SFTP download: folder picker error: {e}");
                None
            }
            Err(e) => {
                tracing::warn!("SFTP download: picker channel closed: {e}");
                None
            }
        };
        let Some(dest_dir) = picked else {
            // User cancelled or picker failed — nothing to do.
            return;
        };
        tracing::info!(
            "SFTP download: dest dir = {}, {} entr{} to fetch",
            dest_dir.display(),
            entries.len(),
            if entries.len() == 1 { "y" } else { "ies" }
        );

        // Iterate the chosen entries and dispatch each download. We do this
        // inside a single `update` so the callback invocations share one main-
        // thread turn rather than bouncing back to the executor per item.
        let _ = cx.update(|cx| {
            for (name, _is_dir, remote_path) in &entries {
                // Local filename = the entry's basename. We deliberately don't
                // recreate the remote directory hierarchy under `dest_dir` —
                // a flat dump matches what a typical SFTP client does for a
                // multi-selection download.
                let local_path = dest_dir.join(name);
                tracing::info!(
                    "SFTP download: dispatching remote={remote_path} -> local={}",
                    local_path.display()
                );
                on_download(
                    remote_path.clone(),
                    local_path.to_string_lossy().into_owned(),
                    cx,
                );
            }
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Ellipsis (overflow) menu button — upload / download / refresh / mkdir
// ---------------------------------------------------------------------------

/// Render the ellipsis button shown at the right of the path bar.
///
/// Clicking it opens a [`ContextMenuController`] anchored to the click
/// position with these actions: upload, download, refresh, new folder.
/// The menu is non-sticky — every item click invokes its handler and
/// dismisses the menu.
///
/// `on_upload` / `on_download` / `on_navigate` / `cwd` are threaded through
/// here as `Rc` clones captured per-render. Items are disabled when the
/// corresponding callback is `None` (e.g. no active terminal).
fn render_panel_ellipsis_button(
    entity: WeakEntity<SftpPanel>,
    context_menu: Option<Entity<crate::components::context_menu::ContextMenuController>>,
    tooltip_ctrl: Option<Entity<crate::components::tooltip::TooltipController>>,
    on_upload: Option<Rc<dyn Fn(String, String, &mut App)>>,
    on_download: Option<Rc<dyn Fn(String, String, &mut App)>>,
    on_navigate: Option<Rc<dyn Fn(String, &mut App)>>,
    on_mkdir: Option<Rc<dyn Fn(String, &mut App)>>,
    cwd: Option<Arc<String>>,
    // `entity` is also captured above for use in the click handlers. Kept
    // as a separate param so we can clone it into each item's closure.
    _entity_dup: WeakEntity<SftpPanel>,
) -> impl IntoElement {
    let btn_id = ElementId::Name("sftp-panel-ellipsis-btn".into());
    // Faint resting bg (alpha ~30%) so the button is visible without
    // dominating the path bar.
    let rest_bg = rgba((surface_hover() << 8) | 0x33);
    let hover_bg_rgba = rgba((surface_hover() << 8) | 0xFF);
    let tooltip_text = t!("sftp_tab.actions").to_string();

    div()
        .id(btn_id.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .flex_shrink_0()
        .rounded(px(4.0))
        .cursor_pointer()
        .bg(rest_bg)
        .with_transition(btn_id)
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg_rgba)
            } else {
                el.bg(rest_bg)
            }
        })
        .when_some(tooltip_ctrl.clone(), |el, ctrl| {
            el.on_hover(move |hovered, w, cx| {
                if *hovered {
                    ctrl.update(cx, |t, cx| {
                        t.show(tooltip_text.clone(), w.mouse_position(), cx);
                    });
                } else {
                    ctrl.update(cx, |t, cx| {
                        t.hide(cx);
                    });
                }
            })
        })
        .on_click(move |e, _w, cx| {
            if let Some(ref tc) = tooltip_ctrl {
                tc.update(cx, |t, cx| t.dismiss(cx));
            }
            let Some(ref cm) = context_menu else {
                return;
            };
            let upload_label = t!("sftp.upload").to_string();
            let download_label = t!("sftp.download").to_string();
            let refresh_label = t!("sftp.refresh").to_string();
            let mkdir_label = t!("sftp_tab.mkdir").to_string();

            let mut items: Vec<ContextMenuItem> = Vec::new();

            if on_upload.is_some() {
                let entity = entity.clone();
                let on_upload = on_upload.clone();
                let cwd = cwd.clone();
                items.push(
                    ContextMenuItem::new(upload_label.clone(), move |_w, cx| {
                        trigger_upload(entity.clone(), on_upload.as_ref(), cwd.as_ref(), cx);
                    })
                    .with_icon("icons/upload.svg"),
                );
            }
            if on_download.is_some() {
                let entity = entity.clone();
                let on_download = on_download.clone();
                let cwd = cwd.clone();
                items.push(
                    ContextMenuItem::new(download_label.clone(), move |_w, cx| {
                        trigger_download_from_button(
                            entity.clone(),
                            on_download.as_ref(),
                            cwd.as_ref(),
                            cx,
                        );
                    })
                    .with_icon("icons/download.svg"),
                );
            }
            if on_navigate.is_some() {
                let entity = entity.clone();
                items.push(
                    ContextMenuItem::new(refresh_label.clone(), move |_w, cx| {
                        let _ = entity.update(cx, |view, cx| {
                            view.trigger_refresh(cx);
                        });
                    })
                    .with_icon("icons/refresh-cw.svg"),
                );
            }
            if on_mkdir.is_some() {
                let entity = entity.clone();
                items.push(
                    ContextMenuItem::new(mkdir_label.clone(), move |w, cx| {
                        let _ = entity.update(cx, |view, cx| {
                            view.start_make_folder(w, cx);
                        });
                    })
                    .with_icon("icons/plus.svg"),
                );
            }
            {
                let cur_show_hidden = entity
                    .read_with(cx, |view, _| view.show_hidden)
                    .unwrap_or(false);
                let hidden_label = if cur_show_hidden {
                    t!("sftp_tab.hide_hidden").to_string()
                } else {
                    t!("sftp_tab.show_hidden").to_string()
                };
                let entity = entity.clone();
                items.push(
                    ContextMenuItem::new(hidden_label, move |_w, cx| {
                        let _ = entity.update(cx, |view, cx| {
                            view.toggle_hidden(cx);
                        });
                    })
                    .with_icon("icons/eye.svg"),
                );
            }

            let state = ContextMenuState {
                position: e.position(),
                items,
                header: None,
                open: false,
                sticky: false,
            };
            cm.update(cx, |c, cx| {
                c.show(state, cx);
            });
            cx.stop_propagation();
        })
        .child(
            svg()
                .path("icons/ellipsis.svg")
                .size(px(14.0))
                .text_color(rgb(text_muted())),
        )
}

/// Upload button handler: open a native multi-select file picker and upload
/// each chosen file into the current remote cwd. Mirrors
/// [`trigger_batch_download`] but in the opposite direction.
///
/// Cancellation is silent: dismissing the picker uploads nothing.
fn trigger_upload(
    entity: WeakEntity<SftpPanel>,
    on_upload: Option<&Rc<dyn Fn(String, String, &mut App)>>,
    cwd: Option<&Arc<String>>,
    cx: &mut App,
) {
    let Some(on_upload) = on_upload else {
        return;
    };
    let on_upload = on_upload.clone();
    let Some(cwd) = cwd else {
        return;
    };
    let cwd = cwd.as_str().to_string();

    // Multi-select picker. On macOS both files and directories can be
    // chosen; on Windows/Linux the native dialog is an either-or toggle,
    // so we request files only — directories still upload via drag & drop.
    // The backend's `sftp_upload` stats each path and dispatches to the
    // file or directory upload flow accordingly — directories get tar+gz'd
    // locally, uploaded, then extracted remotely via `tar xzf`.
    let rx = cx.prompt_for_paths(upload_picker_options(
        t!("sftp.upload_prompt").to_string().into(),
    ));

    cx.spawn(async move |cx| {
        let picked = match rx.await {
            Ok(Ok(Some(paths))) => Some(paths),
            Ok(Ok(None)) => None,
            Ok(Err(_e)) => {
                tracing::warn!("SFTP upload: file picker error: {_e}");
                None
            }
            Err(_e) => {
                tracing::warn!("SFTP upload: picker channel closed: {_e}");
                None
            }
        };
        let Some(paths) = picked else {
            return;
        };
        if paths.is_empty() {
            return;
        }

        // Clear the multi-selection so the upload doesn't look like it's
        // acting on the highlighted rows.
        let _ = entity.update(cx, |view, cx| {
            view.release_focus(None, cx);
        });

        let _ = cx.update(|cx| {
            for local in &paths {
                let name = local
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| local.to_string_lossy().into_owned());
                let remote = join_remote_path(&cwd, &name);
                on_upload(local.to_string_lossy().into_owned(), remote, cx);
            }
        });
    })
    .detach();
}

/// Download button handler: collect the current multi-selection (or, if none,
/// do nothing — the user must select entries first) and run the same batch
/// download flow as the context menu. Re-uses [`trigger_batch_download`] so
/// behaviour stays consistent between the two entry points.
fn trigger_download_from_button(
    entity: WeakEntity<SftpPanel>,
    on_download: Option<&Rc<dyn Fn(String, String, &mut App)>>,
    cwd: Option<&Arc<String>>,
    cx: &mut App,
) {
    // Read the current selection + cwd + entries from the panel so we can
    // resolve remote paths. If nothing is selected, bail silently — the
    // toolbar button is a convenience for acting on an existing selection,
    // not a replacement for the right-click flow.
    let entries = entity.read_with(cx, |view, _cx| {
        let cwd_str = view.cwd.as_ref().map(|s| s.as_str()).unwrap_or("/");
        view.entries
            .iter()
            .filter(|e| e.name != "." && e.name != ".." && view.selected.contains(e.name.as_str()))
            .map(|e| {
                let p = join_remote_path(cwd_str, &e.name);
                (e.name.clone(), e.is_dir, p)
            })
            .collect::<Vec<_>>()
    });
    let Ok(entries) = entries else {
        return;
    };
    if entries.is_empty() {
        return;
    }
    let _ = entity.update(cx, |view, cx| {
        view.release_focus(None, cx);
    });
    let _ = cwd; // cwd is read from the entity above to stay fresh
    trigger_batch_download(entries, on_download, cx);
}

impl crate::views::panel::PanelPane for SftpPanel {
    fn panel_id(&self) -> &'static str {
        "sftp"
    }

    fn panel_icon(&self) -> &'static str {
        "icons/folder.svg"
    }

    fn panel_order(&self) -> u32 {
        10
    }
}
