//! Shared rendering primitives for the SFTP file panels.
//!
//! Extracted from the near-identical local/remote halves of
//! [`super::panel`] and reused by the sidebar SFTP panel in
//! `views::panel::sftp`. Every function takes the per-side `id_prefix`
//! (or a fully-formed id) so the extracted markup produces exactly the
//! same element / transition IDs as the original inline copies.

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_component::VirtualListScrollHandle;
use gpui_component::input::InputState;
use gpui_component::scroll::Scrollbar;
use rust_i18n::t;
use rustc_hash::FxHashSet;

use crate::color::*;
use crate::components::host_selector::PanelSide;
use crate::components::input::StyledInput;
use crate::components::list_row::mono_font;
use crate::motion::{EASE_OUT, EASE_STANDARD, RADIUS_SM, duration_fast};

use super::view::SftpTabView;

// ---------------------------------------------------------------------------
// Side helpers
// ---------------------------------------------------------------------------

/// Per-side element-ID prefix for the SFTP tab panels.
pub(super) fn tab_id_prefix(side: PanelSide) -> &'static str {
    match side {
        PanelSide::Left => "sftp-tab-left",
        PanelSide::Right => "sftp-tab-right",
    }
}

/// The opposite panel side — used for cross-panel operations.
pub(super) fn other_side(side: PanelSide) -> PanelSide {
    match side {
        PanelSide::Left => PanelSide::Right,
        PanelSide::Right => PanelSide::Left,
    }
}

/// Click handler that opens the host-selector overlay for `side`. Shared by
/// the host chip and the disconnected panel's "Select Host" button.
pub(super) fn open_host_selector_handler(
    entity: &WeakEntity<SftpTabView>,
    side: PanelSide,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_e, w, cx| {
        let _ = entity.update(cx, |view, cx| {
            view.host_selector_open_for = Some(side);
            let hosts = view.hosts.clone();
            if let Some(ref overlay) = view.host_selector {
                overlay.update(cx, |o, cx| {
                    o.set_hosts(hosts);
                    o.open(w, cx);
                });
            }
            cx.notify();
        });
    }
}

// ---------------------------------------------------------------------------
// Remote path helpers
// ---------------------------------------------------------------------------

/// Join a remote path component onto a remote cwd string, handling the
/// trailing-slash cases. POSIX-style (forward slash).
pub(crate) fn join_remote_path(cwd: &str, name: &str) -> String {
    if cwd.ends_with('/') {
        format!("{}{}", cwd, name)
    } else {
        format!("{}/{}", cwd, name)
    }
}

/// Compute the parent path of a remote cwd string. Returns "/" for root.
pub(crate) fn remote_parent(cwd: &str) -> String {
    let mut parts: Vec<&str> = cwd.split('/').filter(|s| !s.is_empty()).collect();
    parts.pop();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Resolve a listing row's navigation target: `.` stays on the cwd,
/// `..` goes to the parent, anything else joins onto the cwd.
pub(crate) fn remote_target_path(cwd: &str, name: &str) -> String {
    if name == "." {
        cwd.to_string()
    } else if name == ".." {
        remote_parent(cwd)
    } else {
        join_remote_path(cwd, name)
    }
}

// ---------------------------------------------------------------------------
// Listing rows (sort + ".." row + fixed row sizes)
// ---------------------------------------------------------------------------

/// Sort comparator for local listings: directories first, then
/// case-insensitive by name.
pub(crate) fn cmp_dirs_first(
    a: &crabport_sftp::FileEntry,
    b: &crabport_sftp::FileEntry,
) -> std::cmp::Ordering {
    match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// Sort comparator for remote listings: `.` and `..` first, then
/// case-insensitive by name.
pub(crate) fn cmp_remote_listing(
    a: &crabport_sftp::FileEntry,
    b: &crabport_sftp::FileEntry,
) -> std::cmp::Ordering {
    match (a.name.as_str(), b.name.as_str()) {
        (".", _) => std::cmp::Ordering::Less,
        (_, ".") => std::cmp::Ordering::Greater,
        ("..", _) => std::cmp::Ordering::Less,
        (_, "..") => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// Unified file-row height across both the terminal SFTP side panel and the
/// full-screen SFTP tab.
pub(crate) const SFTP_ROW_HEIGHT: f32 = 28.0;

/// Sort `entries` with `cmp`, prepend the `..` parent-navigation row,
/// and precompute the uniform 28px row-size table for the virtual list.
pub(crate) fn build_entry_rows(
    mut entries: Vec<crabport_sftp::FileEntry>,
    cmp: fn(&crabport_sftp::FileEntry, &crabport_sftp::FileEntry) -> std::cmp::Ordering,
) -> (Rc<Vec<crabport_sftp::FileEntry>>, Rc<Vec<Size<Pixels>>>) {
    entries.sort_by(cmp);
    let mut all_entries: Vec<crabport_sftp::FileEntry> = vec![crabport_sftp::FileEntry {
        name: "..".into(),
        is_dir: true,
        size: None,
        permissions: None,
        modified: None,
    }];
    all_entries.extend(entries);

    let item_sizes = Rc::new(
        all_entries
            .iter()
            .map(|_| Size {
                width: px(0.0),
                height: px(SFTP_ROW_HEIGHT),
            })
            .collect::<Vec<_>>(),
    );
    (Rc::new(all_entries), item_sizes)
}

// ---------------------------------------------------------------------------
// Column formatting helpers
// ---------------------------------------------------------------------------

/// Format a byte count as a human-readable string (e.g. "1.2 KB", "3.4 MB").
/// Returns an empty string for `None` (directories or unavailable).
fn format_size(opt: Option<u64>) -> String {
    match opt {
        None => String::new(),
        Some(bytes) => {
            const KB: f64 = 1024.0;
            const MB: f64 = 1024.0 * 1024.0;
            const GB: f64 = 1024.0 * 1024.0 * 1024.0;
            let b = bytes as f64;
            if b >= GB {
                format!("{:.1} GB", b / GB)
            } else if b >= MB {
                format!("{:.1} MB", b / MB)
            } else if b >= KB {
                format!("{:.1} KB", b / KB)
            } else {
                format!("{} B", bytes)
            }
        }
    }
}

/// Format a Unix timestamp (seconds) as "YYYY-MM-DD HH:MM".
/// Returns an empty string for `None`.
fn format_modified(opt: Option<i64>) -> String {
    match opt {
        None => String::new(),
        Some(secs) => {
            // Civil-time conversion from Unix epoch seconds, no external crate.
            // Algorithm: Howard Hinnant's "days_from_civil" in reverse.
            let days = secs.div_euclid(86400);
            let secs_of_day = secs.rem_euclid(86400) as u32;
            let hour = secs_of_day / 3600;
            let minute = (secs_of_day % 3600) / 60;

            // Convert days since epoch to (y, m, d).
            let z = days + 719468; // epoch 1970-01-01 → civil 0000-03-01
            let era = if z >= 0 { z } else { z - 146096 } / 146097;
            let doe = z - era * 146097; // [0, 146097)
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
            let y = yoe + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
            let mp = (5 * doy + 2) / 153; // [0, 11]
            let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
            let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
            let year = if m <= 2 { y + 1 } else { y };

            format!("{:04}-{:02}-{:02} {:02}:{:02}", year, m, d, hour, minute)
        }
    }
}

/// Render the 3 metadata columns (size, permissions, modified) for a file row,
/// using the same monospace muted treatment as the right-hand SFTP panel.
fn render_metadata_columns(
    size: Option<u64>,
    permissions: &Option<String>,
    modified: Option<i64>,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .font_family(mono_font())
        .text_xs()
        .text_color(rgb(text_muted()))
        .opacity(0.75)
        .child(
            div()
                .w(px(76.0))
                .text_right()
                .whitespace_nowrap()
                .overflow_hidden()
                .child(format_size(size)),
        )
        .child(
            div()
                .w(px(86.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(permissions.clone().unwrap_or_default()),
        )
        .child(
            div()
                .w(px(116.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(format_modified(modified)),
        )
}

// ---------------------------------------------------------------------------
// Host selector opening (chip / disconnected button)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Drag-over tracking
// ---------------------------------------------------------------------------

/// `on_drag_move` listener that keeps a panel's `drag_over` flag in sync
/// with whether the cursor is inside the list bounds. Generic over the
/// drag payload type `T`.
pub(super) fn panel_drag_over_tracker<T: 'static>(
    entity: &WeakEntity<SftpTabView>,
    side: PanelSide,
) -> impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |e, _w, cx| {
        let _ = entity.update(cx, |view, cx| {
            let panel = view.panel_mut(side);
            let should = e.bounds.contains(&e.event.position);
            if panel.drag_over != should {
                panel.drag_over = should;
                cx.notify();
            }
        });
    }
}

/// Zero-size canvas that registers a window-level `FileDropEvent`
/// listener during paint. When the OS reports the drag has left the
/// window entirely (`Exited`), `on_exit` runs so the drop-zone overlay
/// doesn't get stuck visible — `on_drag_move` can't catch this because
/// `Exited` is not a `MouseMoveEvent`.
pub(crate) fn render_drag_exit_canvas(on_exit: impl Fn(&mut App) + 'static) -> impl IntoElement {
    let on_exit = Rc::new(on_exit);
    canvas(
        |_bounds, _window, _cx| {},
        move |_bounds, _state, window, _cx| {
            window.on_mouse_event({
                let on_exit = on_exit.clone();
                move |event: &FileDropEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if matches!(event, FileDropEvent::Exited) {
                        on_exit(cx);
                    }
                }
            });
        },
    )
    .w_0()
    .h_0()
}

// ---------------------------------------------------------------------------
// Row visuals
// ---------------------------------------------------------------------------

/// Persistent blue accent bar on the left edge of a selected row. The
/// bar is always rendered but its opacity is eased in/out via a
/// transition so selection changes animate smoothly.
pub(crate) fn render_selection_bar(bar_id: String, is_selected: bool) -> impl IntoElement {
    let bar_id = ElementId::Name(SharedString::from(bar_id));
    div()
        .id(bar_id.clone())
        .absolute()
        .top(px(2.0))
        .bottom(px(2.0))
        .left_0()
        .w(px(2.0))
        .rounded(px(1.0))
        .bg(rgb(btn_primary_bg()))
        .opacity(0.0)
        .with_transition(bar_id)
        .transition_when_else(
            is_selected,
            duration_fast(),
            EASE_STANDARD,
            |el| el.opacity(1.0),
            |el| el.opacity(0.0),
        )
}

/// Attach the shared visual tail to an SFTP tab file row, matching the
/// right-hand SFTP panel's exact visual treatment: blue tinted selection bg +
/// left accent bar, `term_blue()` folder icons, `arrow-left` parent icon,
/// dimmed dotfiles, monospace metadata columns, and subtle folder chevrons.
#[allow(clippy::too_many_arguments)]
pub(super) fn file_row_visuals(
    row: Stateful<Div>,
    transition_id: ElementId,
    id_prefix: &str,
    i: usize,
    name: String,
    is_dir: bool,
    entity: WeakEntity<SftpTabView>,
    side: PanelSide,
    is_highlighted: bool,
    is_selected: bool,
    is_renaming: bool,
    rename_input: Option<Entity<InputState>>,
    entry_size: Option<u64>,
    entry_permissions: Option<String>,
    entry_modified: Option<i64>,
) -> impl IntoElement {
    let is_parent = name == "..";
    let is_hidden = name.starts_with('.') && !is_parent;
    let icon_path = if is_parent {
        "icons/arrow-left.svg"
    } else if is_dir {
        "icons/folder.svg"
    } else {
        "icons/file.svg"
    };
    let icon_color = if is_dir && !is_parent {
        term_blue()
    } else {
        text_muted()
    };

    row.with_transition(transition_id)
        .on_hover({
            let name = name.clone();
            move |hovered, _w, cx| {
                let _ = entity.update(cx, |view, cx| {
                    let panel = view.panel_mut(side);
                    if *hovered {
                        panel.hovered = Some(name.clone());
                    } else if panel.hovered.as_deref() == Some(name.as_str()) {
                        panel.hovered = None;
                    }
                    cx.notify();
                });
            }
        })
        .transition_when_else(
            is_highlighted || is_selected,
            duration_fast(),
            EASE_OUT,
            move |el| {
                if is_selected {
                    el.bg(rgba((term_blue() << 8) | 0x20))
                } else {
                    el.bg(rgb(surface_hover()))
                }
            },
            |el| el.bg(rgba((surface_hover() << 8) | 0x00)),
        )
        .relative()
        .child(render_selection_bar(
            format!("{id_prefix}-bar-{i}"),
            is_selected,
        ))
        .child(
            svg()
                .path(icon_path)
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(rgb(icon_color))
                .when(is_hidden, |el| el.opacity(0.6)),
        )
        .when_some(
            if is_renaming { rename_input } else { None },
            |el, input| {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(StyledInput::new(format!("{id_prefix}-rename-{i}"), input).xsmall()),
                )
                .child(render_metadata_columns(
                    entry_size,
                    &entry_permissions,
                    entry_modified,
                ))
            },
        )
        .when(!is_renaming, |el| {
            el.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .text_color(rgb(if is_parent || is_hidden {
                                text_muted()
                            } else {
                                text_primary()
                            }))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(name.clone()),
                    )
                    .when(is_dir && !is_parent, |el| {
                        el.child(
                            svg()
                                .path("icons/chevron-right.svg")
                                .size(px(11.0))
                                .flex_shrink_0()
                                .text_color(rgb(text_muted()))
                                .opacity(if is_highlighted { 0.85 } else { 0.35 }),
                        )
                    }),
            )
            .child(render_metadata_columns(
                entry_size,
                &entry_permissions,
                entry_modified,
            ))
        })
}

/// Compact Ghostty-style 24px status footer shared between the right-hand SFTP
/// panel and both panes of the full-screen SFTP tab.
pub(crate) fn render_sftp_status_footer(entry_count: usize, selected_count: usize) -> Div {
    div()
        .h(px(24.0))
        .flex_shrink_0()
        .px_2p5()
        .border_t_1()
        .border_color(rgb(border()))
        .bg(rgb(bg_tab_bar()))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .font_family(mono_font())
        .text_xs()
        .text_color(rgb(text_muted()))
        .child(t!("sftp.footer_items", count = entry_count).to_string())
        .when(selected_count > 0, |el| {
            el.child(
                div()
                    .text_color(rgb(term_blue()))
                    .child(t!("sftp.footer_selected", count = selected_count).to_string()),
            )
        })
}

/// Shared inline "new folder" input row used above the file list in both the
/// right-hand SFTP panel and the full-screen SFTP tab.
pub(crate) fn render_sftp_mkdir_row(id: SharedString, input: Entity<InputState>) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("{id}-row")))
        .w_full()
        .h(px(SFTP_ROW_HEIGHT))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px(px(14.0))
        .bg(rgba((surface_hover() << 8) | 0x55))
        .border_b_1()
        .border_color(rgb(border()))
        .child(
            svg()
                .path("icons/folder.svg")
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(rgb(term_blue())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .rounded(RADIUS_SM)
                .child(StyledInput::new(id, input).xsmall()),
        )
}

// ---------------------------------------------------------------------------
// Scroll + action button chrome
// ---------------------------------------------------------------------------

/// Scrollbar overlay: absolutely positioned on the list's right edge,
/// transparent track, thumb only on hover — so rows keep full width.
pub(crate) fn render_scrollbar_overlay(
    scroll_handle: &VirtualListScrollHandle,
) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .right_0()
        .bottom_0()
        .w(px(16.0))
        .child(
            Scrollbar::vertical(scroll_handle)
                .viewport_from_layout()
                .mode(gpui_component::scroll::ScrollbarMode::Hover),
        )
}

// ---------------------------------------------------------------------------
// Selection helpers (plain click, Ctrl/Cmd toggle, Shift range select)
// ---------------------------------------------------------------------------

/// Update `selected` and `anchor` for a left-click on `clicked_name` against
/// the currently **rendered** row order (`rendered_entries`).
///
/// - `Shift + click`: selects every selectable (`!= "." && != ".."`) rendered
///   entry between `anchor` and `clicked_name` (inclusive), keeping `anchor`
///   fixed so subsequent Shift-clicks expand or shrink from the same pivot.
///   Replaces the prior selection unless `secondary` (Ctrl/Cmd) is also held.
/// - `Ctrl/Cmd + click`: toggles `clicked_name` and moves `anchor` to it.
/// - Plain click: selects only `clicked_name` and sets `anchor` to it.
pub(crate) fn apply_selection_click(
    selected: &mut FxHashSet<String>,
    anchor: &mut Option<String>,
    rendered_entries: &[crabport_sftp::FileEntry],
    clicked_name: &str,
    shift: bool,
    secondary: bool,
) {
    if clicked_name == "." || clicked_name == ".." {
        return;
    }

    if shift {
        let anchor_idx = anchor
            .as_deref()
            .and_then(|a| rendered_entries.iter().position(|e| e.name == a));
        let target_idx = rendered_entries.iter().position(|e| e.name == clicked_name);
        if let (Some(a), Some(t)) = (anchor_idx, target_idx) {
            if !secondary {
                selected.clear();
            }
            let (lo, hi) = if a <= t { (a, t) } else { (t, a) };
            for entry in &rendered_entries[lo..=hi] {
                if entry.name != "." && entry.name != ".." {
                    selected.insert(entry.name.clone());
                }
            }
            return;
        }
    }

    if secondary {
        if selected.contains(clicked_name) {
            selected.remove(clicked_name);
        } else {
            selected.insert(clicked_name.to_string());
        }
        *anchor = Some(clicked_name.to_string());
    } else {
        selected.clear();
        selected.insert(clicked_name.to_string());
        *anchor = Some(clicked_name.to_string());
    }
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::apply_selection_click;

    fn entry(name: &str, is_dir: bool) -> crabport_sftp::FileEntry {
        crabport_sftp::FileEntry {
            name: name.to_string(),
            is_dir,
            size: None,
            permissions: None,
            modified: None,
        }
    }

    #[test]
    fn shift_click_selects_rendered_range_forward_and_backward() {
        let rows = vec![
            entry("..", true),
            entry("alpha", true),
            entry("beta", false),
            entry("gamma", false),
            entry("delta", false),
            entry("epsilon", false),
        ];
        let mut selected = FxHashSet::default();
        let mut anchor = None;

        // First click establishes anchor at "beta".
        apply_selection_click(&mut selected, &mut anchor, &rows, "beta", false, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 1);
        assert!(selected.contains("beta"));

        // Shift+click forward to "delta" selects beta, gamma, delta (anchor stays "beta").
        apply_selection_click(&mut selected, &mut anchor, &rows, "delta", true, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 3);
        assert!(selected.contains("beta"));
        assert!(selected.contains("gamma"));
        assert!(selected.contains("delta"));

        // Shift+click backward to "alpha" pivots around "beta" → alpha, beta.
        apply_selection_click(&mut selected, &mut anchor, &rows, "alpha", true, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 2);
        assert!(selected.contains("alpha"));
        assert!(selected.contains("beta"));
        assert!(!selected.contains(".."));

        // Ctrl+Shift+click adds another range without clearing existing selection.
        apply_selection_click(&mut selected, &mut anchor, &rows, "epsilon", true, true);
        assert_eq!(selected.len(), 5);
        assert!(selected.contains("alpha"));
        assert!(selected.contains("epsilon"));
    }

    #[test]
    fn shift_click_without_anchor_falls_back_to_single_select() {
        let rows = vec![entry("..", true), entry("a.txt", false), entry("b.txt", false)];
        let mut selected = FxHashSet::default();
        let mut anchor = None;

        apply_selection_click(&mut selected, &mut anchor, &rows, "b.txt", true, false);
        assert_eq!(anchor.as_deref(), Some("b.txt"));
        assert_eq!(selected.len(), 1);
        assert!(selected.contains("b.txt"));
    }
}
