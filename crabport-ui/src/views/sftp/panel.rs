//! Panel rendering for `SftpTabView`.
//!
//! A single `render_panel` method handles both left and right panels,
//! each of which can be local or remote. This is a separate `impl` block
//! from the one in [`super::view`]. Rust allows multiple `impl` blocks
//! per type.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::v_virtual_list;
use crabport_core::t;

use crate::color::*;
use crate::components::button::Button;
use crate::components::context_menu::{ContextMenuItem, ContextMenuState};
use crate::components::dialog::{AlertSeverity, AlertState};
use crate::components::drop_zone_overlay::DropZoneOverlay;
use crate::components::host_selector::PanelSide;
use crate::components::input::StyledInput;
use crate::components::list_row::mono_font;
use crate::motion::{EASE_STANDARD, RADIUS_LG, RADIUS_SM, duration_fast};
use crate::views::panel::scaffold;
use gpui_animation::animation::TransitionExt;

use super::drag::{LocalFileDragValue, SftpDragValue, collect_drag_items};
use super::helpers::render_panel_ellipsis_button;
use super::helpers::{
    trigger_batch_download, trigger_remote_to_remote_transfer, trigger_upload,
    trigger_upload_from_local,
};
use super::pane::{
    SFTP_ROW_HEIGHT, SftpDirTransition, SftpPathHighlight, apply_selection_click, build_entry_rows,
    cmp_dirs_first, cmp_remote_listing, file_row_visuals, join_remote_path,
    open_host_selector_handler, other_side, panel_drag_over_tracker, remote_target_path,
    render_drag_exit_canvas, render_scrollbar_overlay, render_sftp_mkdir_row,
    render_sftp_parent_row, render_sftp_status_footer, should_defer_multiselect_collapse,
    tab_id_prefix,
};
use super::view::{PanelHost, SftpTabView};

/// Render the column header row above the file list, aligned with the 28px
/// padded file rows below (`px_1p5` list + `px_2` row = 14px horizontal inset)
/// and styled to match the right-hand SFTP panel's Ghostty-style bar chrome.
fn render_column_header(id_prefix: &str) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("{id_prefix}-header")))
        .w_full()
        .h(px(24.0))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px(px(14.0))
        .bg(rgb(bg_tab_bar()))
        .border_b_1()
        .border_color(rgb(border()))
        // Icon spacer — matches the 14px icon in each row.
        .child(div().w(px(14.0)).flex_shrink_0())
        // Name column (flex_1) — matches the row's name container.
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(t!("sftp_tab.col_name").to_string()),
        )
        // Metadata column headers — matches `render_metadata_columns` widths + gap_2.
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_shrink_0()
                .font_family(mono_font())
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(
                    div()
                        .w(px(76.0))
                        .text_right()
                        .child(t!("sftp_tab.col_size").to_string()),
                )
                .child(
                    div()
                        .w(px(86.0))
                        .child(t!("sftp_tab.col_permissions").to_string()),
                )
                .child(
                    div()
                        .w(px(116.0))
                        .child(t!("sftp_tab.col_modified").to_string()),
                ),
        )
}

/// Host selector pill button on the SFTP tab's top toolbar (click to switch
/// between Local and remote SSH hosts). Matches the panel's compact 24px
/// control height, crisp hairline border, and hover easing.
fn render_host_selector_pill(
    id_prefix: &str,
    icon_path: &'static str,
    icon_color: u32,
    os_icon_path: Option<&'static str>,
    label: String,
    entity: &WeakEntity<SftpTabView>,
    side: PanelSide,
) -> impl IntoElement {
    let chip_id = ElementId::Name(format!("{id_prefix}-host").into());
    let rest_bg = rgb(surface_hover());
    let hover_bg = rgb(surface_active());
    div()
        .id(chip_id.clone())
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .h(px(24.0))
        .max_w(px(160.0))
        .min_w_0()
        .flex_shrink_0()
        .rounded(RADIUS_SM)
        .bg(rest_bg)
        .border_1()
        .border_color(rgb(border()))
        .cursor_pointer()
        .with_transition(chip_id)
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rest_bg)
            }
        })
        .on_click(open_host_selector_handler(entity, side))
        .child(if let Some(os_path) = os_icon_path {
            crate::icons::color_icon(os_path, px(13.0)).into_any_element()
        } else {
            svg()
                .path(icon_path)
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(rgb(icon_color))
                .into_any_element()
        })
        .child(
            div()
                .text_xs()
                .text_color(rgb(text_primary()))
                .truncate()
                .child(label),
        )
        .child(
            svg()
                .path("icons/chevron-down.svg")
                .size(px(11.0))
                .flex_shrink_0()
                .text_color(rgb(text_muted())),
        )
}

impl SftpTabView {
    /// Render a single panel (left or right). The panel can be local or
    /// remote — the render logic adapts based on `PanelHost`.
    pub(super) fn render_panel(
        &mut self,
        side: PanelSide,
        entity: &WeakEntity<Self>,
        tooltip_ctrl: &Option<Entity<crate::components::tooltip::TooltipController>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel = self.panel(side);
        match &panel.host {
            PanelHost::Disconnected => self
                .render_disconnected_panel(side, entity, tooltip_ctrl, _window, cx)
                .into_any_element(),
            PanelHost::Remote { .. } => self
                .render_remote_panel(side, entity, tooltip_ctrl, _window, cx)
                .into_any_element(),
            PanelHost::Local => self
                .render_local_panel(side, entity, tooltip_ctrl, _window, cx)
                .into_any_element(),
        }
    }

    // -----------------------------------------------------------------------
    // Disconnected panel
    // -----------------------------------------------------------------------

    pub(super) fn render_disconnected_panel(
        &mut self,
        side: PanelSide,
        entity: &WeakEntity<Self>,
        _tooltip_ctrl: &Option<Entity<crate::components::tooltip::TooltipController>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id_prefix = tab_id_prefix(side);

        div()
            .h_full()
            .w_full()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(rgb(bg_base()))
            .gap_3()
            .child(
                div()
                    .size(px(48.0))
                    .rounded(RADIUS_LG)
                    .bg(rgb(surface_hover()))
                    .border_1()
                    .border_color(rgb(border()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path("icons/server.svg")
                            .size(px(22.0))
                            .text_color(rgb(text_muted())),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(text_muted()))
                    .child(t!("sftp_tab.disconnected_hint").to_string()),
            )
            .child(
                Button::new(ElementId::Name(
                    format!("{id_prefix}-select-host-btn").into(),
                ))
                .primary()
                .w(px(140.0))
                .centered(true)
                .child(t!("sftp_tab.select_host_btn").to_string())
                .on_click(open_host_selector_handler(entity, side)),
            )
    }

    // -----------------------------------------------------------------------
    // Local panel
    // -----------------------------------------------------------------------

    pub(super) fn render_local_panel(
        &mut self,
        side: PanelSide,
        entity: &WeakEntity<Self>,
        tooltip_ctrl: &Option<Entity<crate::components::tooltip::TooltipController>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let panel = self.panel(side);
        // Sort + prepend ".."
        let (all_entries, item_sizes) = build_entry_rows(
            panel.local_entries.iter().cloned().collect(),
            cmp_dirs_first,
        );
        let scroll_handle = panel.scroll.clone();
        let local_cwd = panel.local_cwd.clone();
        let path_input = panel.path_input.clone();

        // The "other" panel — for cross-panel operations
        let other_side = other_side(side);
        let other_panel = self.panel(other_side);
        let _other_is_remote = other_panel.host.is_remote();
        let other_on_download = other_panel.on_download.clone();

        let on_upload = panel.on_upload.clone();
        let _on_download = panel.on_download.clone();
        let _on_upload_for_drop = on_upload.clone();
        let drag_over = panel.drag_over
            && cx.has_active_drag()
            && !crabport_file_drag::is_external_drag_active();
        let entity_for_drop = entity.clone();
        let entity_for_list = entity.clone();
        let renaming_entry = panel.renaming.clone();
        let rename_input = panel.rename_input.clone();
        let mkdir_pending = panel.mkdir_pending.is_some();
        let mkdir_input = panel.mkdir_input.clone();
        let entry_count = panel
            .local_entries
            .iter()
            .filter(|e| e.name != "." && e.name != "..")
            .count();
        let selected_count = panel.selected.len();
        let parent_dir = local_cwd.parent().map(|p| p.to_path_buf());
        let can_go_up = parent_dir.is_some();

        let id_prefix = tab_id_prefix(side);
        let local_cwd_str = local_cwd.to_string_lossy().into_owned();

        let refresh_btn = {
            let entity_refresh = entity.clone();
            scaffold::panel_refresh_button(
                format!("{id_prefix}-refresh-btn"),
                24.0,
                true,
                panel.is_refreshing(),
                panel.refresh_nonce,
                "sftp.refresh",
                tooltip_ctrl.clone(),
                move |_e, _w, cx| {
                    let _ = entity_refresh.update(cx, |view, cx| {
                        view.refresh_listing(side, cx);
                    });
                },
            )
        };

        div()
            .h_full()
            .w_full()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .bg(rgb(bg_base()))
            .relative()
            // Top toolbar — matches the right-hand SFTP panel (`px_2 py_2 border_b_1`).
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(border()))
                    .child(render_host_selector_pill(
                        id_prefix,
                        "icons/hard-drive.svg",
                        term_blue(),
                        None,
                        t!("sftp_tab.local").to_string(),
                        entity,
                        side,
                    ))
                    .child(SftpPathHighlight::new(
                        SharedString::from(format!("{id_prefix}-local-path-flash")),
                        local_cwd_str.clone(),
                        div()
                            .w_full()
                            .when_some(path_input.clone(), |el, input| {
                                el.child(
                                    StyledInput::new(
                                        SharedString::from(format!("{id_prefix}-path")),
                                        input,
                                    )
                                    .xsmall()
                                    .prefix(
                                        svg()
                                            .path("icons/folder.svg")
                                            .size(px(12.0))
                                            .text_color(rgb(term_blue())),
                                    ),
                                )
                            })
                            .into_any_element(),
                    ))
                    .child(refresh_btn)
                    // Ellipsis overflow menu: refresh / new folder /
                    // toggle hidden / close panel.
                    .child(render_panel_ellipsis_button(
                        side,
                        entity.clone(),
                        self.context_menu.clone(),
                        tooltip_ctrl.clone(),
                        panel.show_hidden,
                        false,
                        None,
                        None,
                        None,
                        None,
                    )),
            )
            // Column header — outside the scroll container so the
            // scrollbar (absolute top_0..bottom_0 inside the container
            // below) only spans the file-list area, not the header.
            .child(render_column_header(id_prefix))
            // Pinned parent-directory row (`..`) fixed above the scrolling list.
            .child({
                let entity_up = entity.clone();
                let parent_dir = parent_dir.clone();
                render_sftp_parent_row(
                    SharedString::from(format!("{id_prefix}-local-parent-row")),
                    local_cwd_str.clone(),
                    can_go_up,
                    move |w, cx| {
                        if let Some(ref parent) = parent_dir {
                            let _ = entity_up.update(cx, |view, cx| {
                                view.local_navigate(side, parent.clone(), cx);
                                view.release_panel_focus(side, Some(w), cx);
                            });
                        }
                    },
                )
            })
            // Inline "new folder" input — shown above the list when the
            // user has triggered "new folder" from the ellipsis menu.
            // Press Enter to commit, click away / Esc to cancel.
            .when(mkdir_pending, |el| {
                el.when_some(mkdir_input.clone(), |el, input| {
                    el.child(render_sftp_mkdir_row(
                        SharedString::from(format!("{id_prefix}-mkdir")),
                        input,
                    ))
                })
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .px_1p5()
                    .py_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // Drop zone for remote→local drag (download) or
                    // remote→remote drag (download to temp then upload).
                    .on_drop::<SftpDragValue>(move |drag, w, cx| {
                        let entity = entity_for_drop.clone();
                        let on_download = other_on_download.clone();
                        let local_cwd = local_cwd.clone();
                        let source_side = drag.source_side;
                        let _ = entity.update(cx, |view, cx| {
                            view.panel_mut(side).drag_over = false;
                            if source_side != side {
                                view.release_panel_focus(source_side, Some(w), cx);
                            }
                            cx.notify();
                        });
                        // Same-panel drop: no-op.
                        if drag.source_side == side {
                            return;
                        }
                        // The drag came from a remote panel (the other
                        // panel). Use the source panel's on_download to
                        // download every dragged file to this local panel's cwd.
                        if let Some(cb) = on_download {
                            for item in &drag.items {
                                let local_dest = local_cwd.join(&item.name);
                                cb(
                                    item.path.clone(),
                                    local_dest.to_string_lossy().into_owned(),
                                    cx,
                                );
                            }
                        }
                    })
                    .on_drag_move::<SftpDragValue>(panel_drag_over_tracker(
                        &entity_for_list,
                        side,
                        move |drag: &SftpDragValue| drag.source_side != side,
                    ))
                    .child(SftpDirTransition::new(
                        SharedString::from(format!("{id_prefix}-local-dir-nav")),
                        local_cwd_str,
                        v_virtual_list(
                            cx.entity(),
                            SharedString::from(format!("{id_prefix}-entries")),
                            item_sizes.clone(),
                            move |this, range, _window, cx| {
                                let all_entries = &all_entries;
                                range
                                    .map(|i| {
                                        let entry = &all_entries[i];
                                        let name = entry.name.clone();
                                        let is_dir = entry.is_dir;
                                        let entry_size = entry.size;
                                        let entry_permissions = entry.permissions.clone();
                                        let entry_modified = entry.modified;

                                        let cwd_ref = this.panel(side).local_cwd.clone();
                                        let target_path: PathBuf = if name == ".." {
                                            cwd_ref.parent().unwrap_or(&cwd_ref).to_path_buf()
                                        } else {
                                            cwd_ref.join(&name)
                                        };

                                        let entity = cx.entity().downgrade();
                                        let context_menu = this.context_menu.clone();
                                        let alert_controller = this.alert_controller.clone();
                                        let other_side = super::pane::other_side(side);
                                        let other_on_upload_for_ctx =
                                            this.panel(other_side).on_upload.clone();
                                        let other_on_upload_batch_for_ctx =
                                            this.panel(other_side).on_upload_batch.clone();
                                        let other_remote_cwd_for_ctx =
                                            this.panel(other_side).remote_cwd.clone();
                                        let other_is_remote =
                                            this.panel(other_side).host.is_remote();
                                        let is_hovered =
                                            this.panel(side).hovered.as_deref() == Some(name.as_str());
                                        let force_highlight =
                                            this.panel(side).context_menu_entry.as_deref()
                                                == Some(name.as_str());
                                        let is_selected =
                                            this.panel(side).selected.contains(name.as_str())
                                                && name != "..";
                                        let is_highlighted = is_hovered || force_highlight;
                                        let is_renaming =
                                            renaming_entry.as_deref() == Some(name.as_str());
                                        let row_rename_input = rename_input.clone();
                                        let row_id = ElementId::Name(
                                            format!("{id_prefix}-{i}").into(),
                                        );
                                        let row_id_for_transition = row_id.clone();
                                        let draggable = name != "..";
                                        let drag_items = if draggable {
                                            collect_drag_items(
                                                &name,
                                                is_dir,
                                                entry_size,
                                                entry_modified,
                                                target_path.to_string_lossy().into_owned(),
                                                all_entries,
                                                &this.panel(side).selected,
                                                |entry_name| {
                                                    cwd_ref
                                                        .join(entry_name)
                                                        .to_string_lossy()
                                                        .into_owned()
                                                },
                                            )
                                        } else {
                                            Vec::new()
                                        };
                                        let drag_source_side = side;

                                        let row = div()
                                            .id(row_id.clone())
                                            .h(px(SFTP_ROW_HEIGHT))
                                            .w_full()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .px_2()
                                            .rounded(RADIUS_SM)
                                            .cursor_pointer()
                                            .when(draggable, |el| {
                                                el.on_drag(
                                                    LocalFileDragValue {
                                                        items: drag_items.clone(),
                                                        source_side: drag_source_side,
                                                    },
                                                    |drag_value, _offset, _w, cx| {
                                                        cx.new(|_| drag_value.clone())
                                                    },
                                                )
                                            })
                                            .on_mouse_down(MouseButton::Left, {
                                                let name = name.clone();
                                                let is_dir = is_dir;
                                                let target = target_path.clone();
                                                let entity = entity.clone();
                                                let rendered_entries = all_entries.clone();
                                                move |event, w, cx| {
                                                    if is_dir && event.click_count == 2 {
                                                        let _ = entity.update(cx, |view, cx| {
                                                            view.local_navigate(side, target.clone(), cx);
                                                            view.release_panel_focus(side, Some(w), cx);
                                                        });
                                                        return;
                                                    }
                                                    if name == ".." {
                                                        return;
                                                    }
                                                    let _ = entity.update(cx, |view, cx| {
                                                        let panel = view.panel_mut(side);
                                                        if should_defer_multiselect_collapse(
                                                            &panel.selected,
                                                            &name,
                                                            event.modifiers.shift,
                                                            event.modifiers.secondary(cx),
                                                        ) {
                                                            return;
                                                        }
                                                        apply_selection_click(
                                                            &mut panel.selected,
                                                            &mut panel.selection_anchor,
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
                                                        || event.modifiers().shift
                                                        || event.modifiers().secondary(cx)
                                                    {
                                                        return;
                                                    }
                                                    let _ = entity.update(cx, |view, cx| {
                                                        let panel = view.panel_mut(side);
                                                        if panel.selected.len() > 1
                                                            && panel.selected.contains(name.as_str())
                                                        {
                                                            panel.selected.clear();
                                                            panel.selected.insert(name.clone());
                                                            panel.selection_anchor = Some(name.clone());
                                                            cx.notify();
                                                        }
                                                    });
                                                }
                                            })
                                            .on_mouse_down(MouseButton::Right, {
                                                let name = name.clone();
                                                let target_path = target_path.clone();
                                                let entity = entity.clone();
                                                move |event, _w, cx| {
                                                    let Some(ref cm) = context_menu else {
                                                        return;
                                                    };
                                                    let pos = event.position;
                                                    let menu_entries = entity
                                                        .update(cx, |view, cx| -> Vec<(String, bool, String)> {
                                                            let panel = view.panel_mut(side);
                                                            if !panel.selected.contains(name.as_str()) {
                                                                panel.selected.clear();
                                                                if name != ".." {
                                                                    panel.selected.insert(name.clone());
                                                                    panel.selection_anchor = Some(name.clone());
                                                                } else {
                                                                    panel.selection_anchor = None;
                                                                }
                                                            }
                                                            panel.context_menu_entry = Some(name.clone());
                                                            cx.notify();
                                                            let cwd_str = panel.local_cwd.to_string_lossy().into_owned();
                                                            panel.local_entries
                                                                .iter()
                                                                .filter(|e| {
                                                                    e.name != ".."
                                                                        && panel.selected.contains(e.name.as_str())
                                                                })
                                                                .map(|e| {
                                                                    let p = join_remote_path(&cwd_str, &e.name);
                                                                    (e.name.clone(), e.is_dir, p)
                                                                })
                                                                .collect()
                                                        })
                                                        .unwrap_or_default();
                                                    let mut items: Vec<ContextMenuItem> = Vec::new();

                                                    // Upload selected local files to the other panel's remote host.
                                                    if !menu_entries.is_empty() && other_is_remote && other_on_upload_for_ctx.is_some() {
                                                        let to_upload = menu_entries.clone();
                                                        let on_upload = other_on_upload_for_ctx.clone();
                                                        let on_upload_batch = other_on_upload_batch_for_ctx.clone();
                                                        let remote_cwd = other_remote_cwd_for_ctx.clone();
                                                        let entity_for_clear = entity.clone();
                                                        let count = to_upload.len();
                                                        let label = if count == 1 {
                                                            t!("sftp.upload").to_string()
                                                        } else {
                                                            t!("sftp.upload_n", count = count).to_string()
                                                        };
                                                        items.push(ContextMenuItem::new(label, move |w, cx| {
                                                            let _ = entity_for_clear.update(cx, |view, cx| {
                                                                view.release_panel_focus(side, Some(w), cx);
                                                            });
                                                            let on_upload = on_upload.clone();
                                                            let on_upload_batch = on_upload_batch.clone();
                                                            let remote_cwd = remote_cwd.clone();
                                                            if let (Some(cb), Some(rwd)) = (on_upload, remote_cwd) {
                                                                let rwd = rwd.as_str().to_string();
                                                                let items: Vec<(String, String)> = to_upload
                                                                    .iter()
                                                                    .map(|(n, _, local_path)| {
                                                                        let remote = join_remote_path(&rwd, n);
                                                                        (local_path.clone(), remote)
                                                                    })
                                                                    .collect();
                                                                if items.len() == 1 {
                                                                    cb(items[0].0.clone(), items[0].1.clone(), cx);
                                                                } else if let Some(batch_cb) = on_upload_batch {
                                                                    batch_cb(items, cx);
                                                                } else {
                                                                    for (local, remote) in &items {
                                                                        cb(local.clone(), remote.clone(), cx);
                                                                    }
                                                                }
                                                            }
                                                        }));
                                                    }

                                                    // Rename (single selection only).
                                                    if menu_entries.len() == 1 && name != ".." {
                                                        let entry_name = menu_entries[0].0.clone();
                                                        let entity_for_rename = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.rename").to_string(),
                                                            move |window, cx| {
                                                                let _ = entity_for_rename.update(cx, |view, cx| {
                                                                    view.start_rename(side, entry_name.clone(), false, window, cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Delete.
                                                    if !menu_entries.is_empty() && name != ".." {
                                                        let to_delete = menu_entries.clone();
                                                        let alert_controller = alert_controller.clone();
                                                        let entity_for_delete = entity.clone();
                                                        items.push(
                                                            ContextMenuItem::new(t!("sftp.delete").to_string(), move |_w, cx| {
                                                                let Some(ref ac) = alert_controller else { return };
                                                                let to_delete = to_delete.clone();
                                                                let entity_for_clear = entity_for_delete.clone();
                                                                let prompt_target = if to_delete.len() == 1 {
                                                                    to_delete[0].0.clone()
                                                                } else {
                                                                    format!("{} ({})", to_delete[0].0, to_delete.len())
                                                                };
                                                                ac.update(cx, |c, cx| {
                                                                    c.show(
                                                                        AlertState {
                                                                            severity: AlertSeverity::Danger,
                                                                            title: t!("sftp.delete_title").to_string().into(),
                                                                            description: Some(
                                                                                t!("sftp.delete_prompt", name = prompt_target.as_str())
                                                                                    .to_string()
                                                                                    .into(),
                                                                            ),
                                                                            confirm_label: t!("sftp.delete_confirm").to_string().into(),
                                                                            cancel_label: t!("terminal.host_key_cancel").to_string().into(),
                                                                            on_confirm: Some(Rc::new(move |w, cx| {
                                                                                let mut first_err: Option<(std::path::PathBuf, std::io::Error)> = None;
                                                                                for (_, _, p) in &to_delete {
                                                                                    let path = std::path::PathBuf::from(p);
                                                                                    let res = if path.is_dir() {
                                                                                        std::fs::remove_dir_all(&path)
                                                                                    } else {
                                                                                        std::fs::remove_file(&path)
                                                                                    };
                                                                                    if let Err(err) = res {
                                                                                        tracing::warn!("local delete failed for {}: {err}", path.display());
                                                                                        if first_err.is_none() {
                                                                                            first_err = Some((path, err));
                                                                                        }
                                                                                    }
                                                                                }
                                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                                    if let Some((path, err)) = first_err {
                                                                                        view.notify_local_fs_error(
                                                                                            t!("sftp.notif_delete_failed_title").to_string(),
                                                                                            &path,
                                                                                            &err,
                                                                                            cx,
                                                                                        );
                                                                                    }
                                                                                    let panel = view.panel_mut(side);
                                                                                    panel.local_entries =
                                                                                        SftpTabView::read_local_dir_filtered(&panel.local_cwd, panel.show_hidden);
                                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                                });
                                                                            })),
                                                                            ..AlertState::default()
                                                                        },
                                                                        cx,
                                                                    );
                                                                });
                                                            }).danger(true),
                                                        );
                                                    }

                                                    if items.is_empty() && name == ".." {
                                                        let target = target_path.clone();
                                                        let entity_for_enter = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.enter").to_string(),
                                                            move |w, cx| {
                                                                let _ = entity_for_enter.update(cx, |view, cx| {
                                                                    view.local_navigate(side, target.clone(), cx);
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                            },
                                                        ));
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
                                            });
                                        file_row_visuals(
                                            row,
                                            row_id_for_transition,
                                            id_prefix,
                                            i,
                                            name,
                                            is_dir,
                                            entity,
                                            side,
                                            is_highlighted,
                                            is_selected,
                                            is_renaming,
                                            row_rename_input,
                                            entry_size,
                                            entry_permissions,
                                            entry_modified,
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            },
                        )
                        .track_scroll(&scroll_handle)
                        .into_any_element(),
                    ))
                    .child(render_scrollbar_overlay(
                        SharedString::from(format!("{id_prefix}-scrollbar")),
                        &scroll_handle,
                    ))
                    .child(
                        DropZoneOverlay::new(drag_over)
                            .hint(t!("sftp_tab.drop_download_hint").to_string())
                            .id(SharedString::from(format!("{id_prefix}-drop-overlay"))),
                    )
                    // Canvas to catch FileDropEvent::Exited for external drags.
                    .child({
                        let entity = entity_for_list.clone();
                        render_drag_exit_canvas(move |cx| {
                            let _ = entity.update(cx, |view, cx| {
                                let panel = view.panel_mut(side);
                                if panel.drag_over {
                                    panel.drag_over = false;
                                    cx.notify();
                                }
                            });
                        })
                    }),
            )
            // Ghostty-style status footer matching the right-hand SFTP panel.
            .child(render_sftp_status_footer(
                SharedString::from(format!("{id_prefix}-local-footer")),
                entry_count,
                selected_count,
            ))
    }

    // -----------------------------------------------------------------------
    // Remote panel
    // -----------------------------------------------------------------------

    pub(super) fn render_remote_panel(
        &mut self,
        side: PanelSide,
        entity: &WeakEntity<Self>,
        tooltip_ctrl: &Option<Entity<crate::components::tooltip::TooltipController>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let panel = self.panel(side);
        let show_hidden = panel.show_hidden;
        let visible_remote: Vec<crabport_sftp::FileEntry> = panel
            .remote_entries
            .iter()
            .filter(|e| {
                e.name != "."
                    && e.name != ".."
                    && (show_hidden || !e.name.starts_with('.'))
            })
            .cloned()
            .collect();
        let entry_count = visible_remote.len();
        // Sort entries: ".", "..", dirs, files — same as sftp.rs.
        let (all_entries, item_sizes) =
            build_entry_rows(visible_remote, cmp_remote_listing);
        let scroll_handle = panel.scroll.clone();
        let cwd = panel.remote_cwd.clone();
        let path_input = panel.path_input.clone();
        let on_download = panel.on_download.clone();
        let on_upload = panel.on_upload.clone();
        let on_upload_batch = panel.on_upload_batch.clone();
        let _on_delete = panel.on_delete.clone();
        let _on_rename = panel.on_rename.clone();
        let _on_edit = panel.on_edit.clone();
        let on_upload_for_drop = on_upload.clone();
        let on_upload_batch_for_local_drop = on_upload_batch.clone();
        let on_upload_batch_for_drop = on_upload_batch.clone();
        let on_upload_for_r2r = on_upload.clone();
        let on_upload_batch_for_r2r = on_upload_batch.clone();
        let cwd_for_drop_1 = cwd.clone();
        let cwd_for_drop_2 = cwd.clone();
        let cwd_for_r2r_drop = cwd.clone();
        let drag_over = panel.drag_over
            && cx.has_active_drag()
            && !crabport_file_drag::is_external_drag_active();
        let connect_count = panel.connect_count;
        let entity_for_drop_1 = entity.clone();
        let entity_for_drop_2 = entity.clone();
        let entity_for_r2r_drop = entity.clone();
        let entity_for_list = entity.clone();
        let renaming_entry = panel.renaming.clone();
        let rename_input = panel.rename_input.clone();
        let mkdir_pending = panel.mkdir_pending.is_some();
        let mkdir_input = panel.mkdir_input.clone();
        let selected_count = panel.selected.len();
        let on_navigate = panel.on_navigate.clone();
        let context_menu = self.context_menu.clone();
        let alert_controller = self.alert_controller.clone();

        // The "other" panel — for remote-to-remote drag transfers.
        let other_side = other_side(side);
        let other_panel = self.panel(other_side);
        let other_is_remote = other_panel.host.is_remote();
        let other_on_download_for_r2r = other_panel.on_download.clone();

        let host_label = match &panel.host {
            PanelHost::Remote { host_name, .. } => host_name.clone(),
            _ => t!("sftp_tab.no_host").to_string(),
        };

        // The terminal for rendering (zero-size, keeps frame pump alive)
        let terminal_entity = panel.host.terminal().cloned();
        let remote_os_icon = terminal_entity
            .as_ref()
            .and_then(|t| t.read(cx).detected_os_id())
            .and_then(|id| crate::icons::os_icon(&id));

        let id_prefix = tab_id_prefix(side);
        let cwd_str = cwd.as_deref().map(String::as_str).unwrap_or("/");
        let can_go_up = cwd_str != "/" && !cwd_str.is_empty();

        let refresh_btn = {
            let entity_refresh = entity.clone();
            scaffold::panel_refresh_button(
                format!("{id_prefix}-refresh-btn"),
                24.0,
                true,
                panel.is_refreshing(),
                panel.refresh_nonce,
                "sftp.refresh",
                tooltip_ctrl.clone(),
                move |_e, _w, cx| {
                    let _ = entity_refresh.update(cx, |view, cx| {
                        view.refresh_listing(side, cx);
                    });
                },
            )
        };

        let upload_btn = on_upload.clone().map(|cb| {
            let entity_upload = entity.clone();
            let on_upload_batch = on_upload_batch.clone();
            let cwd = cwd.clone();
            scaffold::panel_icon_button(
                format!("{id_prefix}-upload-btn"),
                24.0,
                true,
                "icons/upload.svg",
                "sftp.upload",
                tooltip_ctrl.clone(),
                move |_e, _w, cx| {
                    trigger_upload(
                        entity_upload.clone(),
                        side,
                        Some(&cb),
                        on_upload_batch.as_ref(),
                        cwd.as_ref(),
                        cx,
                    );
                },
            )
        });

        div()
            .h_full()
            .w_full()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .bg(rgb(bg_base()))
            .relative()
            // Top toolbar — matches the right-hand SFTP panel (`px_2 py_2 border_b_1`).
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(border()))
                    .child(render_host_selector_pill(
                        id_prefix,
                        "icons/server.svg",
                        term_green(),
                        remote_os_icon,
                        host_label,
                        entity,
                        side,
                    ))
                    .child(SftpPathHighlight::new(
                        SharedString::from(format!("{id_prefix}-remote-path-flash")),
                        cwd_str.to_string(),
                        div()
                            .w_full()
                            .when_some(path_input.clone(), |el, input| {
                                el.child(
                                    StyledInput::new(
                                        SharedString::from(format!("{id_prefix}-path")),
                                        input,
                                    )
                                    .xsmall()
                                    .prefix(
                                        svg()
                                            .path("icons/folder.svg")
                                            .size(px(12.0))
                                            .text_color(rgb(term_blue())),
                                    ),
                                )
                            })
                            .into_any_element(),
                    ))
                    .child(refresh_btn)
                    .when_some(upload_btn, |el, b| el.child(b))
                    // Ellipsis overflow menu: download / upload / refresh /
                    // new folder / toggle hidden / close panel.
                    .child(render_panel_ellipsis_button(
                        side,
                        entity.clone(),
                        self.context_menu.clone(),
                        tooltip_ctrl.clone(),
                        panel.show_hidden,
                        true,
                        on_download.clone(),
                        on_upload.clone(),
                        on_upload_batch.clone(),
                        cwd.clone(),
                    )),
            )
            // Column header — outside the scroll container so the
            // scrollbar (absolute top_0..bottom_0 inside the container
            // below) only spans the file-list area, not the header.
            .child(render_column_header(id_prefix))
            // Pinned parent-directory row (`..`) fixed above the scrolling list.
            .when_some(on_navigate.clone(), |el, cb| {
                let parent = remote_target_path(cwd_str, "..");
                let entity_up = entity.clone();
                el.child(render_sftp_parent_row(
                    SharedString::from(format!("{id_prefix}-remote-parent-row")),
                    cwd_str.to_string(),
                    can_go_up,
                    move |w, cx| {
                        if can_go_up {
                            cb(parent.clone(), cx);
                            let _ = entity_up.update(cx, |view, cx| {
                                view.release_panel_focus(side, Some(w), cx);
                            });
                        }
                    },
                ))
            })
            // Inline "new folder" input — shown above the list when the
            // user has triggered "new folder" from the ellipsis menu.
            // Press Enter to commit, click away / Esc to cancel.
            .when(mkdir_pending, |el| {
                el.when_some(mkdir_input.clone(), |el, input| {
                    el.child(render_sftp_mkdir_row(
                        SharedString::from(format!("{id_prefix}-mkdir")),
                        input,
                    ))
                })
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .px_1p5()
                    .py_1()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // Drop zone for local→remote drag (upload) + external files.
                    .on_drop::<LocalFileDragValue>(move |drag, w, cx| {
                        let on_upload = on_upload.clone();
                        let on_upload_batch = on_upload_batch_for_local_drop.clone();
                        let cwd = cwd_for_drop_1.clone();
                        let entity = entity_for_drop_1.clone();
                        let source_side = drag.source_side;
                        let _ = entity.update(cx, |view, cx| {
                            view.panel_mut(side).drag_over = false;
                            if source_side != side {
                                view.release_panel_focus(source_side, Some(w), cx);
                            }
                            cx.notify();
                        });
                        // Same-panel drop: no-op.
                        if drag.source_side == side {
                            return;
                        }
                        if let Some(rwd) = cwd {
                            let rwd = rwd.as_str().to_string();
                            let items: Vec<(String, String)> = drag
                                .items
                                .iter()
                                .map(|item| {
                                    (item.path.clone(), join_remote_path(&rwd, &item.name))
                                })
                                .collect();
                            if items.len() == 1 {
                                if let Some(cb) = on_upload {
                                    cb(items[0].0.clone(), items[0].1.clone(), cx);
                                }
                            } else if items.len() > 1 {
                                if let Some(batch_cb) = on_upload_batch {
                                    batch_cb(items, cx);
                                } else if let Some(cb) = on_upload {
                                    for (local, remote) in items {
                                        cb(local, remote, cx);
                                    }
                                }
                            }
                        }
                    })
                    .on_drop::<ExternalPaths>(move |paths, _w, cx| {
                        let on_upload = on_upload_for_drop.clone();
                        let on_upload_batch = on_upload_batch_for_drop.clone();
                        let cwd = cwd_for_drop_2.clone();
                        let entity = entity_for_drop_2.clone();
                        let _ = entity.update(cx, |view, cx| {
                            let panel = view.panel_mut(side);
                            if panel.drag_over {
                                panel.drag_over = false;
                                cx.notify();
                            }
                        });
                        if crabport_file_drag::is_external_drag_active() {
                            return;
                        }
                        if let Some(cwd) = cwd {
                            let cwd_str = cwd.as_str().to_string();
                            let items: Vec<(String, String)> = paths
                                .paths()
                                .into_iter()
                                .map(|local| {
                                    let name = local
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| local.to_string_lossy().into_owned());
                                    let remote = join_remote_path(&cwd_str, &name);
                                    (local.to_string_lossy().into_owned(), remote)
                                })
                                .collect();
                            if items.is_empty() {
                                return;
                            }
                            if items.len() == 1 {
                                if let Some(cb) = on_upload {
                                    cb(items[0].0.clone(), items[0].1.clone(), cx);
                                }
                            } else if let Some(batch_cb) = on_upload_batch {
                                batch_cb(items, cx);
                            } else {
                                for (local, remote) in &items {
                                    if let Some(cb) = on_upload.as_ref() {
                                        cb(local.clone(), remote.clone(), cx);
                                    }
                                }
                            }
                        }
                    })
                    .on_drag_move::<LocalFileDragValue>(panel_drag_over_tracker(
                        &entity_for_list,
                        side,
                        move |drag: &LocalFileDragValue| drag.source_side != side,
                    ))
                    .on_drag_move::<ExternalPaths>(panel_drag_over_tracker(
                        &entity_for_list,
                        side,
                        |_: &ExternalPaths| !crabport_file_drag::is_external_drag_active(),
                    ))
                    // Drop zone for remote→remote drag: download from
                    // source remote to temp, then upload to this remote.
                    .on_drop::<SftpDragValue>(move |drag, w, cx| {
                        let entity = entity_for_r2r_drop.clone();
                        let on_upload = on_upload_for_r2r.clone();
                        let on_upload_batch = on_upload_batch_for_r2r.clone();
                        let cwd = cwd_for_r2r_drop.clone();
                        let other_on_download = other_on_download_for_r2r.clone();
                        let source_side = drag.source_side;
                        let _ = entity.update(cx, |view, cx| {
                            view.panel_mut(side).drag_over = false;
                            if source_side != side {
                                view.release_panel_focus(source_side, Some(w), cx);
                            }
                            cx.notify();
                        });
                        // Same-panel drop: no-op.
                        if drag.source_side == side {
                            return;
                        }
                        // Only proceed if the source panel is remote (it
                        // should be, since only remote panels emit
                        // SftpDragValue).
                        if !other_is_remote {
                            return;
                        }
                        let entries: Vec<(String, bool, String)> = drag
                            .items
                            .iter()
                            .map(|item| (item.name.clone(), item.is_dir, item.path.clone()))
                            .collect();
                        if entries.is_empty() {
                            return;
                        }
                        trigger_remote_to_remote_transfer(
                            entries,
                            other_on_download.as_ref(),
                            on_upload.as_ref(),
                            on_upload_batch.as_ref(),
                            cwd.as_ref(),
                            cx,
                        );
                    })
                    .on_drag_move::<SftpDragValue>(panel_drag_over_tracker(
                        &entity_for_list,
                        side,
                        move |drag: &SftpDragValue| drag.source_side != side,
                    ))
                    // Hidden terminal view (zero size, keeps frame pump alive)
                    .when_some(terminal_entity.clone(), |el, term| {
                        el.child(div().w_0().h_0().overflow_hidden().child(term))
                    })
                    .child(SftpDirTransition::new(
                        SharedString::from(format!("{id_prefix}-remote-dir-nav")),
                        cwd_str.to_string(),
                        v_virtual_list(
                            cx.entity(),
                            SharedString::from(format!("{id_prefix}-entries")),
                            item_sizes.clone(),
                            move |this, range, _window, cx| {
                                let all_entries = &all_entries;
                                range
                                    .map(|i| {
                                        let entry = &all_entries[i];
                                        let name = entry.name.clone();
                                        let is_dir = entry.is_dir;
                                        let entry_size = entry.size;
                                        let entry_permissions = entry.permissions.clone();
                                        let entry_modified = entry.modified;

                                        let cwd_ref = this.panel(side).remote_cwd.as_ref().map(|s| s.as_str()).unwrap_or("/");
                                        let target_path = remote_target_path(cwd_ref, &name);

                                        let on_navigate = this.panel(side).on_navigate.clone();
                                        let on_download = this.panel(side).on_download.clone();
                                        let on_delete = this.panel(side).on_delete.clone();
                                        let on_rename = this.panel(side).on_rename.clone();
                                        let on_edit = this.panel(side).on_edit.clone();
                                        let on_upload_for_ctx = this.panel(side).on_upload.clone();
                                        let on_upload_batch_for_ctx = this.panel(side).on_upload_batch.clone();
                                        let remote_cwd_for_ctx = this.panel(side).remote_cwd.clone();

                                        // The "other" panel's state for cross-panel ops
                                        let other_side = super::pane::other_side(side);
                                        let other_is_remote = this.panel(other_side).host.is_remote();
                                        let other_local_entries = this.panel(other_side).local_entries.clone();
                                        let other_local_cwd = this.panel(other_side).local_cwd.clone();
                                        let other_on_upload = this.panel(other_side).on_upload.clone();
                                        let other_on_upload_batch = this.panel(other_side).on_upload_batch.clone();
                                        let other_remote_cwd = this.panel(other_side).remote_cwd.clone();

                                        let context_menu = context_menu.clone();
                                        let alert_controller = alert_controller.clone();
                                        let entity = cx.entity().downgrade();
                                        let is_hovered =
                                            this.panel(side).hovered.as_deref() == Some(name.as_str());
                                        let force_highlight =
                                            this.panel(side).context_menu_entry.as_deref()
                                                == Some(name.as_str());
                                        let is_selected =
                                            this.panel(side).selected.contains(name.as_str()) && name != "..";
                                        let is_highlighted = is_hovered || force_highlight;
                                        let is_renaming =
                                            renaming_entry.as_deref() == Some(name.as_str());
                                        let row_rename_input = rename_input.clone();
                                        let row_id = ElementId::Name(
                                            format!("{id_prefix}-{i}").into(),
                                        );
                                        let row_id_for_transition = row_id.clone();
                                        let draggable = name != "." && name != "..";
                                        let drag_items = if draggable {
                                            collect_drag_items(
                                                &name,
                                                is_dir,
                                                entry_size,
                                                entry_modified,
                                                target_path.clone(),
                                                all_entries,
                                                &this.panel(side).selected,
                                                |entry_name| {
                                                    remote_target_path(cwd_ref, entry_name)
                                                },
                                            )
                                        } else {
                                            Vec::new()
                                        };
                                        let drag_source_side = side;
                                        let drag_terminal = this
                                            .panel(side)
                                            .host
                                            .terminal()
                                            .map(|e| e.downgrade());

                                        let row = div()
                                            .id(row_id.clone())
                                            .h(px(SFTP_ROW_HEIGHT))
                                            .w_full()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .px_2()
                                            .rounded(RADIUS_SM)
                                            .cursor_pointer()
                                            .when(draggable, |el| {
                                                el.on_drag(
                                                    SftpDragValue {
                                                        items: drag_items.clone(),
                                                        source_side: drag_source_side,
                                                        terminal: drag_terminal.clone(),
                                                    },
                                                    |drag_value, _offset, _w, cx| {
                                                        cx.new(|_| drag_value.clone())
                                                    },
                                                )
                                            })
                                            .on_mouse_down(MouseButton::Left, {
                                                let name = name.clone();
                                                let is_dir = is_dir;
                                                let on_navigate = on_navigate.clone();
                                                let on_edit = on_edit.clone();
                                                let target = target_path.clone();
                                                let entity = entity.clone();
                                                let rendered_entries = all_entries.clone();
                                                move |event, w, cx| {
                                                    if is_dir && event.click_count == 2 {
                                                        if let Some(ref cb) = on_navigate {
                                                            cb(target.clone(), cx);
                                                        }
                                                        let _ = entity.update(cx, |view, cx| {
                                                            view.release_panel_focus(side, Some(w), cx);
                                                        });
                                                        return;
                                                    }
                                                    if !is_dir && event.click_count == 2 && name != ".." && name != "." {
                                                        if let Some(ref cb) = on_edit {
                                                            cb(target.clone(), cx);
                                                        }
                                                        let _ = entity.update(cx, |view, cx| {
                                                            view.release_panel_focus(side, Some(w), cx);
                                                        });
                                                        return;
                                                    }
                                                    if name == ".." || name == "." {
                                                        return;
                                                    }
                                                    let _ = entity.update(cx, |view, cx| {
                                                        let panel = view.panel_mut(side);
                                                        if should_defer_multiselect_collapse(
                                                            &panel.selected,
                                                            &name,
                                                            event.modifiers.shift,
                                                            event.modifiers.secondary(cx),
                                                        ) {
                                                            return;
                                                        }
                                                        apply_selection_click(
                                                            &mut panel.selected,
                                                            &mut panel.selection_anchor,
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
                                                        let panel = view.panel_mut(side);
                                                        if panel.selected.len() > 1
                                                            && panel.selected.contains(name.as_str())
                                                        {
                                                            panel.selected.clear();
                                                            panel.selected.insert(name.clone());
                                                            panel.selection_anchor = Some(name.clone());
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
                                                    let pos = event.position;
                                                    let menu_entries = entity
                                                        .update(cx, |view, cx| -> Vec<(String, bool, String)> {
                                                            let panel = view.panel_mut(side);
                                                            if !panel.selected.contains(name.as_str()) {
                                                                panel.selected.clear();
                                                                if name != ".." && name != "." {
                                                                    panel.selected.insert(name.clone());
                                                                    panel.selection_anchor = Some(name.clone());
                                                                } else {
                                                                    panel.selection_anchor = None;
                                                                }
                                                            }
                                                            panel.context_menu_entry = Some(name.clone());
                                                            cx.notify();
                                                            let cwd_str = panel
                                                                .remote_cwd
                                                                .as_ref()
                                                                .map(|s| s.as_str())
                                                                .unwrap_or("/");
                                                            panel.remote_entries
                                                                .iter()
                                                                .filter(|e| {
                                                                    e.name != "."
                                                                        && e.name != ".."
                                                                        && panel.selected.contains(e.name.as_str())
                                                                })
                                                                .map(|e| {
                                                                    let p = join_remote_path(cwd_str, &e.name);
                                                                    (e.name.clone(), e.is_dir, p)
                                                                })
                                                                .collect()
                                                        })
                                                        .unwrap_or_default();

                                                    let mut items: Vec<ContextMenuItem> = Vec::new();

                                                    // Enter (single dir).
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
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Open in Editor (single file).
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
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Download.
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
                                                        // If the other panel is remote,
                                                        // this is remote→remote transfer.
                                                        if other_is_remote && other_on_upload.is_some() {
                                                            let other_on_upload = other_on_upload.clone();
                                                            let other_on_upload_batch = other_on_upload_batch.clone();
                                                            let other_remote_cwd = other_remote_cwd.clone();
                                                            let this_on_download = on_download.clone();
                                                            items.push(ContextMenuItem::new(label, move |w, cx| {
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                                // Remote→remote: download to
                                                                // temp, then upload.
                                                                trigger_remote_to_remote_transfer(
                                                                    to_download.clone(),
                                                                    this_on_download.as_ref(),
                                                                    other_on_upload.as_ref(),
                                                                    other_on_upload_batch.as_ref(),
                                                                    other_remote_cwd.as_ref(),
                                                                    cx,
                                                                );
                                                            }));
                                                        } else {
                                                            // Remote→local download
                                                            items.push(ContextMenuItem::new(label, move |w, cx| {
                                                                if to_download.is_empty() {
                                                                    return;
                                                                }
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                                trigger_batch_download(
                                                                    to_download.clone(),
                                                                    on_download.as_ref(),
                                                                    cx,
                                                                );
                                                            }));
                                                        }
                                                    }

                                                    // Upload to remote (from other panel's local cwd).
                                                    if !other_is_remote && !other_local_entries.is_empty() && on_upload_for_ctx.is_some() {
                                                        let local_entries = other_local_entries.clone();
                                                        let local_cwd = other_local_cwd.clone();
                                                        let on_upload = on_upload_for_ctx.clone();
                                                        let on_upload_batch = on_upload_batch_for_ctx.clone();
                                                        let remote_cwd = remote_cwd_for_ctx.clone();
                                                        let entity_for_clear = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.upload").to_string(),
                                                            move |w, cx| {
                                                                let _ = entity_for_clear.update(cx, |view, cx| {
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                                trigger_upload_from_local(
                                                                    local_entries.clone(),
                                                                    local_cwd.clone(),
                                                                    remote_cwd.clone(),
                                                                    on_upload.as_ref(),
                                                                    on_upload_batch.as_ref(),
                                                                    cx,
                                                                );
                                                            },
                                                        ));
                                                    }

                                                    // Rename (single).
                                                    if menu_entries.len() == 1 && name != ".." && on_rename.is_some() {
                                                        let entry_name = menu_entries[0].0.clone();
                                                        let entity_for_rename = entity.clone();
                                                        items.push(ContextMenuItem::new(
                                                            t!("sftp.rename").to_string(),
                                                            move |window, cx| {
                                                                let _ = entity_for_rename.update(cx, |view, cx| {
                                                                    view.start_rename(side, entry_name.clone(), true, window, cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Fallback: enter on "..".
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
                                                                    view.release_panel_focus(side, Some(w), cx);
                                                                });
                                                            },
                                                        ));
                                                    }

                                                    // Delete (supports multi-selection).
                                                    if !menu_entries.is_empty() && name != ".." {
                                                        let to_delete = menu_entries.clone();
                                                        items.push(
                                                            ContextMenuItem::new(t!("sftp.delete").to_string(), {
                                                                let alert_controller = alert_controller.clone();
                                                                let on_delete = on_delete.clone();
                                                                let entity_for_clear = entity.clone();
                                                                move |_w, cx| {
                                                                    let Some(ref ac) = alert_controller else { return };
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
                                                                                title: t!("sftp.delete_title").to_string().into(),
                                                                                description: Some(
                                                                                    t!("sftp.delete_prompt", name = prompt_target.as_str()).to_string().into(),
                                                                                ),
                                                                                confirm_label: t!("sftp.delete_confirm").to_string().into(),
                                                                                cancel_label: t!("terminal.host_key_cancel").to_string().into(),
                                                                                on_confirm: Some(Rc::new(move |w, cx| {
                                                                                    if let Some(ref cb) = on_delete {
                                                                                        for (_, _, remote_path) in &to_delete {
                                                                                            cb(remote_path.clone(), cx);
                                                                                        }
                                                                                    }
                                                                                    let _ = entity_for_clear.update(cx, |view, cx| {
                                                                                        view.release_panel_focus(side, Some(w), cx);
                                                                                    });
                                                                                })),
                                                                                ..AlertState::default()
                                                                            },
                                                                            cx,
                                                                        );
                                                                    });
                                                                }
                                                            }).danger(true),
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
                                            });
                                        file_row_visuals(
                                            row,
                                            row_id_for_transition,
                                            id_prefix,
                                            i,
                                            name,
                                            is_dir,
                                            entity,
                                            side,
                                            is_highlighted,
                                            is_selected,
                                            is_renaming,
                                            row_rename_input,
                                            entry_size,
                                            entry_permissions,
                                            entry_modified,
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            },
                        )
                        .track_scroll(&scroll_handle)
                        .into_any_element(),
                    ))
                    .child(render_scrollbar_overlay(
                        SharedString::from(format!("{id_prefix}-scrollbar")),
                        &scroll_handle,
                    ))
                    .child(
                        DropZoneOverlay::new(drag_over)
                            .hint(t!("sftp.drop_upload_hint").to_string())
                            .id(SharedString::from(format!("{id_prefix}-drop-overlay"))),
                    )
                    .child({
                        let entity = entity_for_list.clone();
                        render_drag_exit_canvas(move |cx| {
                            let _ = entity.update(cx, |view, cx| {
                                let panel = view.panel_mut(side);
                                if panel.drag_over {
                                    panel.drag_over = false;
                                    cx.notify();
                                }
                            });
                        })
                    })
                    // Connection overlay (loading spinner, host-key prompt,
                    // reconnect) — rendered per panel.
                    .when_some(terminal_entity.as_ref(), |el, term| {
                        let (overlay_visible, is_fading_out, log_entries, current_status) = term
                            .read_with(cx, |view, _cx| {
                                let ov = view.overlay_state();
                                let ov = ov.lock();
                                (
                                    ov.is_visible(),
                                    ov.is_fading_out(),
                                    ov.logs.clone(),
                                    ov.status,
                                )
                            });
                        let on_reconnect: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>> =
                            Some(Rc::new({
                                let term = term.clone();
                                move |_e: &ClickEvent, _w: &mut Window, cx: &mut App| {
                                    term.update(cx, |view, cx| {
                                        view.reconnect(cx);
                                    });
                                }
                            }));
                        el.child(
                            crate::views::terminal::connection_overlay::render_connection_overlay(
                                overlay_visible,
                                is_fading_out,
                                current_status,
                                &log_entries,
                                // Encode side into the count so left/right
                                // panels don't share transition IDs. The
                                // `100_000` offset keeps SFTP panel overlay
                                // IDs out of the SSH tab pane-id space
                                // (pane IDs start at 1 and grow slowly);
                                // without this, an SFTP panel's overlay
                                // transition ID would collide with an SSH
                                // tab's, and whichever rendered second
                                // would inherit the other's cached
                                // transition state (e.g. "already faded
                                // out"), making the overlay invisible.
                                100_000 + connect_count * 2 + side as u64,
                                on_reconnect,
                            ),
                        )
                            })
                    )
                    // Ghostty-style status footer matching the right-hand SFTP panel.
                    .child(render_sftp_status_footer(
                        SharedString::from(format!("{id_prefix}-remote-footer")),
                        entry_count,
                        selected_count,
                    ))
    }
}
