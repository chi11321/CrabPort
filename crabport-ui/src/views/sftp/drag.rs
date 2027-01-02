//! Drag payloads for SFTP file rows (single or multi-selected).
//!
//! Both drag types carry a `source_side: PanelSide` so that `on_drop`
//! handlers can short-circuit when files are dropped back onto the same
//! panel they came from (a no-op that would otherwise trigger spurious
//! transfers).

use gpui::prelude::FluentBuilder;
use gpui::*;
use rustc_hash::FxHashSet;

use crate::color::*;
use crate::components::host_selector::PanelSide;
use crate::components::list_row::mono_font;
use crate::views::terminal::TerminalView;

/// One file or directory entry carried inside a drag payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragFileItem {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<i64>,
}

/// Build the list of entries to drag when dragging `clicked_name`.
///
/// If `clicked_name` is part of an active multi-selection (`selected.len() > 1`),
/// returns every selected entry in `all_entries` (placing the dragged row first
/// so the floating drag chip reflects the item under the cursor). Otherwise
/// returns just the single dragged row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_drag_items(
    clicked_name: &str,
    clicked_is_dir: bool,
    clicked_size: Option<u64>,
    clicked_modified: Option<i64>,
    clicked_path: String,
    all_entries: &[crabport_sftp::FileEntry],
    selected: &FxHashSet<String>,
    make_path: impl Fn(&str) -> String,
) -> Vec<DragFileItem> {
    if selected.len() > 1 && selected.contains(clicked_name) {
        let mut items = Vec::with_capacity(selected.len());
        items.push(DragFileItem {
            path: clicked_path,
            name: clicked_name.to_string(),
            is_dir: clicked_is_dir,
            size: clicked_size,
            modified: clicked_modified,
        });
        for entry in all_entries {
            if entry.name == "." || entry.name == ".." || entry.name == clicked_name {
                continue;
            }
            if selected.contains(entry.name.as_str()) {
                items.push(DragFileItem {
                    path: make_path(&entry.name),
                    name: entry.name.clone(),
                    is_dir: entry.is_dir,
                    size: entry.size,
                    modified: entry.modified,
                });
            }
        }
        items
    } else {
        vec![DragFileItem {
            path: clicked_path,
            name: clicked_name.to_string(),
            is_dir: clicked_is_dir,
            size: clicked_size,
            modified: clicked_modified,
        }]
    }
}

/// Render the small floating chip (file/folder icon + name, plus an item-count
/// badge when dragging multiple selected entries). Shared by every drag-payload
/// `Render` impl, including `views::panel::sftp::SftpDragValue`.
pub(crate) fn render_drag_chip(items: &[DragFileItem]) -> Div {
    let (is_dir, name) = items
        .first()
        .map(|first| (first.is_dir, first.name.clone()))
        .unwrap_or_else(|| (false, String::new()));
    let count = items.len();

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .py_1()
        .rounded(px(5.0))
        .bg(rgb(bg_base()))
        .border_1()
        .border_color(rgb(border()))
        .shadow_sm()
        .child(crate::icons::color_icon(
            crate::icons::file_type_icon(&name, is_dir),
            px(14.0),
        ))
        .child(div().text_xs().text_color(rgb(text_primary())).child(name))
        .when(count > 1, |el| {
            el.child(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded_full()
                    .bg(rgba((term_blue() << 8) | 0x33))
                    .font_family(mono_font())
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(term_blue()))
                    .child(count.to_string()),
            )
        })
}

/// Drag payload for local filesystem rows being dragged from a local
/// panel. Dropped onto a remote panel, it triggers single or batch upload.
#[derive(Clone, Debug)]
pub struct LocalFileDragValue {
    pub items: Vec<DragFileItem>,
    /// Which panel originated the drag, so `on_drop` handlers can
    /// short-circuit same-panel drops.
    pub source_side: PanelSide,
}

impl Render for LocalFileDragValue {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        render_drag_chip(&self.items)
    }
}

/// Drag payload for remote SFTP rows being dragged from a remote panel.
/// Dropped onto a local panel, it triggers downloads; dropped onto another
/// remote panel, it triggers a remote-to-remote transfer (download to temp,
/// then upload).
#[derive(Clone, Debug)]
pub struct SftpDragValue {
    pub items: Vec<DragFileItem>,
    /// Which panel originated the drag, so `on_drop` handlers can
    /// short-circuit same-panel drops.
    pub source_side: PanelSide,
    /// Backing terminal entity for the source remote panel, used when the drag
    /// crosses outside the window to promote into an OS-native virtual drag.
    pub terminal: Option<WeakEntity<TerminalView>>,
}

impl Render for SftpDragValue {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        render_drag_chip(&self.items)
    }
}

#[cfg(test)]
mod tests {
    use super::{DragFileItem, collect_drag_items};
    use crabport_sftp::FileEntry;
    use rustc_hash::FxHashSet;

    fn entry(name: &str, is_dir: bool) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            is_dir,
            size: None,
            permissions: None,
            modified: None,
        }
    }

    #[core::prelude::v1::test]
    fn dragging_member_of_multiselect_collects_all_selected_with_dragged_first() {
        let rows = vec![
            entry("..", true),
            entry("alpha.txt", false),
            entry("beta", true),
            entry("gamma.rs", false),
        ];
        let mut selected = FxHashSet::default();
        selected.insert("alpha.txt".to_string());
        selected.insert("beta".to_string());
        selected.insert("gamma.rs".to_string());

        let items = collect_drag_items(
            "beta",
            true,
            None,
            None,
            "/srv/beta".to_string(),
            &rows,
            &selected,
            |n| format!("/srv/{n}"),
        );
        assert_eq!(
            items,
            vec![
                DragFileItem {
                    path: "/srv/beta".to_string(),
                    name: "beta".to_string(),
                    is_dir: true,
                    size: None,
                    modified: None,
                },
                DragFileItem {
                    path: "/srv/alpha.txt".to_string(),
                    name: "alpha.txt".to_string(),
                    is_dir: false,
                    size: None,
                    modified: None,
                },
                DragFileItem {
                    path: "/srv/gamma.rs".to_string(),
                    name: "gamma.rs".to_string(),
                    is_dir: false,
                    size: None,
                    modified: None,
                },
            ]
        );
    }

    #[core::prelude::v1::test]
    fn dragging_unselected_row_drags_only_that_row() {
        let rows = vec![entry("a.txt", false), entry("b.txt", false), entry("c.txt", false)];
        let mut selected = FxHashSet::default();
        selected.insert("a.txt".to_string());
        selected.insert("b.txt".to_string());

        let items = collect_drag_items(
            "c.txt",
            false,
            None,
            None,
            "/srv/c.txt".to_string(),
            &rows,
            &selected,
            |n| format!("/srv/{n}"),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "c.txt");
    }
}
