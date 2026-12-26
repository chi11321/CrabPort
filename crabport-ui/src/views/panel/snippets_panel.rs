//! Snippets panel — a side panel listing saved command snippets.
//!
//! Sibling of [`super::sftp::SftpPanel`] / [`super::history_command_panel`]:
//! renders inside the right-hand panel strip's "Snippets" tab (see
//! `crabport-ui/src/layouts/panel.rs`).
//!
//! Snippets are persisted globally (not scoped to a host) in the Store's
//! `snippets` table. New snippets are added from the History panel's "save"
//! button; this panel lists them with real-time search, and offers two
//! actions per row:
//!
//! - **Run** (`file-terminal.svg`) — writes `command + "\r"` into the active
//!   terminal, executing it immediately.
//! - **Paste** (`clipboard-paste.svg`) — writes the command text without a
//!   trailing Enter so the user can edit before running.
//!
//! Both buttons fade in on row hover (same transition as the History panel).
//! Deletion is intentionally not exposed here — it lives on the full-page
//! Snippets management view.

use std::rc::Rc;
use std::sync::Arc;

use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_component::label::Label;
use gpui_component::v_virtual_list;
use rust_i18n::t;

use super::scaffold::{self, PanelListState};
use crate::color::*;
use crate::components::list_row::mono_font;
use crate::motion::{EASE_OUT, RADIUS_MD, duration_fast};

/// A single saved snippet, mirroring the Store row.
#[derive(Clone, Debug)]
pub struct Snippet {
    pub id: i64,
    pub name: String,
    pub command: String,
}

/// Snippets panel view.
#[derive(Default)]
pub struct SnippetsPanel {
    snippets: Arc<Vec<Snippet>>,
    on_run: Option<Rc<dyn Fn(String, &mut App)>>,
    on_paste: Option<Rc<dyn Fn(String, &mut App)>>,
    /// Global tooltip host for button hover tooltips.
    tooltip: Option<Entity<crate::components::tooltip::TooltipController>>,
    /// Shared search / scroll / hover state.
    list: PanelListState,
}

impl SnippetsPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update the snippet list + callbacks from the active context.
    /// Called by the content layout each render. Snippets are re-read from
    /// the Store here so newly-saved snippets (e.g. via the History panel's
    /// "save" button) show up on the next repaint.
    #[allow(dead_code)]
    pub fn set_state(
        &mut self,
        on_run: Option<Rc<dyn Fn(String, &mut App)>>,
        on_paste: Option<Rc<dyn Fn(String, &mut App)>>,
        tooltip: Entity<crate::components::tooltip::TooltipController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Lazily init the search InputState on the first call.
        self.list.ensure_search_input(
            "panel.search",
            |this, query, cx| {
                this.list.search_query = query;
                cx.notify();
            },
            window,
            cx,
        );

        // Re-read snippets from the Store. Cheap (small table) and keeps
        // the panel in sync with saves from anywhere in the app.
        let store = crate::app_state::AppState::store(cx);
        let new_snippets = if let Ok(rows) = store.lock().snippets() {
            Arc::new(
                rows.into_iter()
                    .map(|s| Snippet {
                        id: s.id,
                        name: s.name,
                        command: s.command,
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            Arc::new(Vec::new())
        };

        let changed = !Arc::ptr_eq(&self.snippets, &new_snippets);
        self.snippets = new_snippets;
        self.on_run = on_run;
        self.on_paste = on_paste;
        self.tooltip = Some(tooltip);
        if changed {
            cx.notify();
        }
    }

    /// The filtered view of `self.snippets` for the current search query.
    /// Case-insensitive substring match on both name and command.
    fn filtered(&self) -> Vec<usize> {
        scaffold::filter_indices(&self.snippets, &self.list.search_query, |s, q| {
            s.name.to_lowercase().contains(q) || s.command.to_lowercase().contains(q)
        })
    }
}

/// Fixed height of each snippet card row (52px card + 6px gap).
const ROW_HEIGHT: f32 = 58.0;

impl Render for SnippetsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search_input = self.list.search_input.clone();
        let on_run = self.on_run.clone();
        let on_paste = self.on_paste.clone();
        let tooltip = self.tooltip.clone();
        let scroll_handle = self.list.scroll_handle.clone();

        // Compute the filtered list + per-row data once per render.
        let total_count = self.snippets.len();
        let filtered_indices = self.filtered();
        let filtered_count = filtered_indices.len();
        let (filtered_for_list, item_sizes, is_empty) =
            scaffold::prepare_list_items(&self.snippets, &filtered_indices, ROW_HEIGHT);
        let hovered_row = self.list.hovered_row;
        let footer_text = if filtered_count == total_count {
            t!("panel.footer_snippets", count = total_count).to_string()
        } else {
            t!(
                "panel.footer_snippets_filtered",
                filtered = filtered_count,
                total = total_count
            )
            .to_string()
        };

        let list = v_virtual_list(
            cx.entity(),
            "snippet-list",
            item_sizes,
            move |_this, range, _window, cx| {
                let filtered = &filtered_for_list;
                let on_run = on_run.clone();
                let on_paste = on_paste.clone();
                let tooltip = tooltip.clone();
                let entity = cx.entity().downgrade();
                range
                    .map(|i| {
                        let s = &filtered[i];
                        let name = s.name.clone();
                        let cmd = s.command.clone();
                        let is_hovered = hovered_row == Some(i);
                        let row_id = ElementId::Name(format!("snippet-{i}").into());

                        // Run button: writes command + Enter into the active
                        // terminal, executing it immediately.
                        let cmd_for_run = cmd.clone();
                        let on_run_for_btn = on_run.clone();
                        let run_btn = scaffold::panel_icon_button_tinted(
                            format!("snippet-run-{i}"),
                            20.0,
                            false,
                            "icons/play.svg",
                            term_green(),
                            "panel.run_tooltip",
                            tooltip.clone(),
                            move |_e, _w, cx| {
                                cx.stop_propagation();
                                if let Some(cb) = on_run_for_btn.as_ref() {
                                    cb(cmd_for_run.clone(), cx);
                                }
                            },
                        );

                        // Paste button: writes the command text (no Enter)
                        // so the user can edit before running.
                        let cmd_for_paste = cmd.clone();
                        let on_paste_for_btn = on_paste.clone();
                        let paste_btn = scaffold::panel_icon_button_tinted(
                            format!("snippet-paste-{i}"),
                            20.0,
                            false,
                            "icons/clipboard-copy.svg",
                            term_cyan(),
                            "panel.paste_tooltip",
                            tooltip.clone(),
                            move |_e, _w, cx| {
                                cx.stop_propagation();
                                if let Some(cb) = on_paste_for_btn.as_ref() {
                                    cb(cmd_for_paste.clone(), cx);
                                }
                            },
                        );

                        let title_text = if name.is_empty() {
                            cmd.clone()
                        } else {
                            name
                        };
                        let cmd_for_dblclick = cmd.clone();
                        let on_paste_for_card = on_paste.clone();
                        let entity_for_hover = entity.clone();

                        div()
                            .h(px(ROW_HEIGHT))
                            .w_full()
                            .pb_1p5()
                            .child(
                                div()
                                    .id(row_id.clone())
                                    .relative()
                                    .h_full()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .justify_center()
                                    .gap_1()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(RADIUS_MD)
                                    .bg(rgb(surface_hover()))
                                    .border_1()
                                    .border_color(rgb(border()))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |e, _w, cx| {
                                        if e.click_count >= 2 {
                                            if let Some(cb) = on_paste_for_card.as_ref() {
                                                cb(cmd_for_dblclick.clone(), cx);
                                            }
                                        }
                                    })
                                    .with_transition(row_id)
                                    .on_hover(move |hovered, _w, cx| {
                                        let _ = entity_for_hover.update(cx, |view, cx| {
                                            if *hovered {
                                                view.list.hovered_row = Some(i);
                                            } else if view.list.hovered_row == Some(i) {
                                                view.list.hovered_row = None;
                                            }
                                            cx.notify();
                                        });
                                    })
                                    .transition_when_else(
                                        is_hovered,
                                        duration_fast(),
                                        EASE_OUT,
                                        |el| {
                                            el.bg(rgb(surface_active()))
                                                .border_color(rgb(input_border_hover()))
                                        },
                                        |el| {
                                            el.bg(rgb(surface_hover()))
                                                .border_color(rgb(border()))
                                        },
                                    )
                                    // Top line: braces icon + snippet title.
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(
                                                svg()
                                                    .path("icons/braces.svg")
                                                    .size(px(12.0))
                                                    .flex_shrink_0()
                                                    .text_color(rgb(term_cyan())),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(text_primary()))
                                                    .whitespace_nowrap()
                                                    .overflow_hidden()
                                                    .text_ellipsis()
                                                    .child(Label::new(title_text)),
                                            ),
                                    )
                                    // Bottom line: monospace command preview.
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .font_family(mono_font())
                                            .text_xs()
                                            .text_color(rgb(text_muted()))
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .child(cmd),
                                    )
                                    // Floating action pill on hover.
                                    .child(scaffold::hover_button_strip(
                                        format!("snippet-btns-{i}"),
                                        is_hovered,
                                        [run_btn.into_any_element(), paste_btn.into_any_element()],
                                    )),
                            )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(&scroll_handle);

        scaffold::panel_shell(
            "snippet-search",
            search_input,
            scaffold::SearchRow::Bare,
            is_empty,
            "icons/braces.svg",
            t!("sidebar.snippets").to_string(),
            Some(footer_text),
            list,
            &scroll_handle,
        )
    }
}

impl crate::views::panel::PanelPane for SnippetsPanel {
    fn panel_id(&self) -> &'static str {
        "snippets"
    }

    fn panel_icon(&self) -> &'static str {
        "icons/braces.svg"
    }

    fn panel_order(&self) -> u32 {
        30
    }
}
