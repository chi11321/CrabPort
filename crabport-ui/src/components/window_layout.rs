//! Shared layout primitives for auxiliary windows that use a narrow
//! tab-button sidebar on the left + a content pane on the right
//! (Settings, About).
//!
//! Both windows render an almost-identical sidebar and root layout.
//! [`render_sidebar_window`] + [`render_tab_sidebar`] encapsulate that
//! pattern so each window only supplies its tab list + content element.

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::color::*;
use crate::components::active_pill::ActivePill;
use crate::components::window_controls::{HAS_CLIENT_CONTROLS, WindowControls};
use crate::motion::{EASE_FLUID, RADIUS_MD, duration_moderate};

/// Render the root layout: full-size bg → sidebar (left) → content column (right).
///
/// On Windows/Linux (`HAS_CLIENT_CONTROLS`), the right column starts with a
/// dedicated non-scrolling `h_11` (44px) header strip above the content pane
/// holding both the window-drag region ([`WindowControlArea::Drag`]) and the
/// minimize / maximize / close [`WindowControls`]. Because the content pane
/// lives below this strip inside `flex_1().min_h_0().overflow_hidden()`,
/// scrollable panes (Settings, Theme Editor, About) clip cleanly beneath the
/// header bar and never scroll under or overlap the window-control buttons.
///
/// On macOS the native transparent title bar handles dragging and traffic
/// lights, so no extra strip is added and the content pane fills the full height.
pub fn render_sidebar_window(
    window_controls_prefix: &'static str,
    sidebar: impl IntoElement,
    content: impl IntoElement,
) -> Div {
    div()
        .size_full()
        .bg(bg_base_rgba())
        .flex()
        .flex_row()
        .relative()
        .child(sidebar)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(HAS_CLIENT_CONTROLS, |el| {
                    el.child(
                        div()
                            .w_full()
                            .h_11()
                            .flex_shrink_0()
                            .relative()
                            .bg(bg_base_rgba())
                            .border_b_1()
                            .border_color(border_rgba())
                            // Drag strip fills the entire header bar behind the
                            // window-control buttons. `occlude` stops ancestor
                            // `track_focus` roots from cancelling Windows'
                            // native `HTCAPTION` drag / double-click maximize;
                            // the buttons painted after this strip call
                            // `occlude_mouse` so their clicks still win.
                            .child(
                                div()
                                    .id("window-drag-strip")
                                    .absolute()
                                    .inset_0()
                                    .window_control_area(WindowControlArea::Drag)
                                    .occlude()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        move |_: &MouseDownEvent, window, _cx| {
                                            crate::components::window_controls::start_window_move(
                                                window,
                                            );
                                        },
                                    )
                                    .on_mouse_up(
                                        MouseButton::Left,
                                        |event: &MouseUpEvent, window, _| {
                                            if event.click_count == 2 {
                                                crate::components::window_controls::toggle_maximize(
                                                    window,
                                                );
                                            }
                                        },
                                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .right_0()
                                    .bottom_0()
                                    .flex()
                                    .items_center()
                                    .pr_2()
                                    .child(WindowControls::new(window_controls_prefix)),
                            ),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .relative()
                        .child(content),
                ),
        )
}

/// One tab entry in a sidebar — a label + an icon path (optional).
pub struct SidebarTabEntry {
    pub id: ElementId,
    pub label: SharedString,
    pub icon: Option<&'static str>,
}

/// Render a vertical sidebar of tab buttons.
///
/// - `id_prefix` — unique per window (e.g. `"settings"`, `"about"`) so element
///   ids don't collide.
/// - `width` — sidebar width in px.
/// - `entries` — one per tab.
/// - `selected_idx` — index of the currently-active tab.
/// - `on_select` — called with the tab index when the user clicks a tab.
pub fn render_tab_sidebar(
    entries: Vec<SidebarTabEntry>,
    width: Pixels,
    selected_idx: usize,
    on_select: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let on_select = std::rc::Rc::new(on_select);
    let rest_bg = rgba((surface_active() << 8) | 0x00);
    let selected_bg = surface_active_rgba();
    let hover_bg = rgba((surface_active() << 8) | 0xCC);
    let selected_hover_bg = btn_bg_hover_rgba();

    div()
        .h_full()
        .w(width)
        .flex_shrink_0()
        .border_r_1()
        .border_color(border_rgba())
        .bg(bg_sidebar_rgba())
        .flex()
        .flex_col()
        .pt(px(if cfg!(target_os = "macos") { 44.0 } else { 10.0 }))
        .px_2()
        .gap_1()
        .children(entries.into_iter().enumerate().map(|(i, entry)| {
            let is_selected = i == selected_idx;
            let on_select = on_select.clone();
            let row_id = entry.id;
            let pill_id = ElementId::NamedChild(row_id.clone().into(), "pill".into());
            let rest_text = rgb(if is_selected {
                text_primary()
            } else {
                text_muted()
            });
            let hover_text = rgb(text_primary());

            div()
                .id(row_id.clone())
                .relative()
                .w_full()
                .h_8()
                .px_2p5()
                .rounded(RADIUS_MD)
                .bg(if is_selected { selected_bg } else { rest_bg })
                .text_color(rest_text)
                .flex()
                .flex_row()
                .items_center()
                .cursor_pointer()
                // Block the top drag strip (see `render_sidebar_window`)
                // beneath this sidebar tab so clicking the tab switches
                // panes instead of starting a window drag on Windows/Linux.
                .occlude()
                .with_transition(row_id)
                .on_click(move |_e, w, cx| {
                    on_select(i, w, cx);
                })
                .transition_when_else(
                    is_selected,
                    duration_moderate(),
                    EASE_FLUID,
                    move |el| el.bg(selected_bg).text_color(hover_text),
                    move |el| el.bg(rest_bg).text_color(rest_text),
                )
                .transition_on_hover(duration_moderate(), EASE_FLUID, move |hovered, el| {
                    if is_selected {
                        if *hovered {
                            el.bg(selected_hover_bg).text_color(hover_text)
                        } else {
                            el.bg(selected_bg).text_color(hover_text)
                        }
                    } else if *hovered {
                        el.bg(hover_bg).text_color(hover_text)
                    } else {
                        el.bg(rest_bg).text_color(rest_text)
                    }
                })
                .child(ActivePill::centered(pill_id, is_selected, 14.0, 32.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2p5()
                        .min_w_0()
                        .when_some(entry.icon, |el, icon| {
                            el.child(
                                svg()
                                    .path(icon)
                                    .size(px(15.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(if is_selected {
                                        term_blue()
                                    } else {
                                        text_muted()
                                    })),
                            )
                        })
                        .child(
                            div()
                                .text_sm()
                                .when(is_selected, |el| el.font_weight(FontWeight::MEDIUM))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(entry.label),
                        ),
                )
        }))
}
