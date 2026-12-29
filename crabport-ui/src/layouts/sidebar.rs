use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use rust_i18n::t;

use crate::app::{CrabportApp, SidebarItem};
use crate::app_state::AppState;
use crate::color::*;
use crate::components::list_row::mono_font;
use crate::motion::{
    EASE_FLUID, RADIUS_MD, SPRING_SMOOTH, SPRING_TACTILE, content_follow, duration_drawer,
    duration_moderate,
};
use crate::windows::AuxWindowKind;

/// Resting width of the Home navigation sidebar in pixels.
const SIDEBAR_WIDTH: f32 = 196.0;

/// Animated active left accent pill for a primary sidebar navigation item.
#[derive(IntoElement)]
struct ActiveNavPill {
    id: ElementId,
    active: bool,
}

impl RenderOnce for ActiveNavPill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sample = Presence::new(self.id, self.active, duration_moderate(), SPRING_TACTILE)
            .sample(window, cx);
        if !sample.is_mounted() {
            return div().absolute().size_0().into_any_element();
        }
        let p = sample.progress;
        let h = (16.0 * p).max(2.0);
        div()
            .absolute()
            .left(px(1.0))
            .top(px((36.0 - h) * 0.5))
            .w(px(3.0))
            .h(px(h))
            .rounded_full()
            .bg(rgb(term_blue()))
            .opacity(p)
            .into_any_element()
    }
}

fn section_label(label: impl Into<SharedString>) -> Div {
    div()
        .px_2p5()
        .pb_1()
        .text_color(rgb(text_muted()))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .opacity(0.65)
        .whitespace_nowrap()
        .child(label.into())
}

fn render_nav_item(
    item: SidebarItem,
    is_selected: bool,
    show: bool,
    handle: &Entity<CrabportApp>,
) -> impl IntoElement {
    let h = handle.clone();
    let row_id = ElementId::Name(format!("sidebar-{item:?}").into());
    let pill_id = ElementId::Name(format!("sidebar-pill-{item:?}").into());
    let rest_bg = rgba((surface_active() << 8) | 0x00);
    let selected_bg = rgb(surface_active());
    let hover_bg = rgba((surface_active() << 8) | 0xCC);
    let selected_hover_bg = rgb(btn_bg_hover());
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
        .h_9()
        .px_2p5()
        .rounded(RADIUS_MD)
        .bg(if is_selected { selected_bg } else { rest_bg })
        .text_color(rest_text)
        .flex()
        .flex_row()
        .items_center()
        .cursor_pointer()
        .with_transition(row_id)
        .on_click(move |_e, _w, cx| {
            h.update(cx, |app, cx| {
                app.sidebar_item = item;
                cx.notify();
            });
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
        .child(ActiveNavPill {
            id: pill_id,
            active: is_selected,
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                .min_w_0()
                .child(
                    svg()
                        .path(item.icon())
                        .size(px(15.0))
                        .flex_shrink_0()
                        .text_color(rgb(if is_selected {
                            term_blue()
                        } else {
                            text_muted()
                        })),
                )
                .child(content_follow(
                    ElementId::Name(format!("sidebar-label-{item:?}").into()),
                    show,
                    px(0.0),
                    div()
                        .text_sm()
                        .when(is_selected, |el| el.font_weight(FontWeight::MEDIUM))
                        .whitespace_nowrap(),
                    item.label(),
                )),
        )
}

fn render_action_row(
    id: &'static str,
    icon: &'static str,
    icon_color: u32,
    label: String,
    trailing: Option<String>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let row_id = ElementId::Name(id.into());
    let rest_bg = rgba((surface_active() << 8) | 0x00);
    let hover_bg = rgba((surface_active() << 8) | 0xCC);
    let rest_text = rgb(text_muted());
    let hover_text = rgb(text_primary());

    div()
        .id(row_id.clone())
        .w_full()
        .h_8()
        .px_2p5()
        .rounded(RADIUS_MD)
        .bg(rest_bg)
        .text_color(rest_text)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .cursor_pointer()
        .with_transition(row_id)
        .on_click(on_click)
        .transition_on_hover(duration_moderate(), EASE_FLUID, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg).text_color(hover_text)
            } else {
                el.bg(rest_bg).text_color(rest_text)
            }
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                .min_w_0()
                .child(
                    svg()
                        .path(icon)
                        .size(px(14.0))
                        .flex_shrink_0()
                        .text_color(rgb(icon_color)),
                )
                .child(div().text_xs().whitespace_nowrap().child(label)),
        )
        .when_some(trailing, |el, badge| {
            el.child(
                div()
                    .font_family(mono_font())
                    .text_size(px(10.0))
                    .text_color(rgb(text_muted()))
                    .opacity(0.65)
                    .flex_shrink_0()
                    .child(badge),
            )
        })
}

pub fn render_sidebar(
    selected: SidebarItem,
    show: bool,
    handle: &Entity<CrabportApp>,
) -> impl IntoElement {
    let h_term = handle.clone();
    let h_sftp = handle.clone();

    div()
        .id("sidebar-container")
        .h_full()
        .flex_shrink_0()
        .overflow_x_hidden()
        .w(px(SIDEBAR_WIDTH))
        .with_transition("sidebar-container")
        .transition_when_else(
            show,
            duration_drawer(),
            SPRING_SMOOTH,
            |el| el.w(px(SIDEBAR_WIDTH)),
            |el| el.w_0(),
        )
        .child(
            div()
                .w(px(SIDEBAR_WIDTH))
                .h_full()
                .border_r_1()
                .border_color(rgb(border()))
                .bg(sidebar_bg_color())
                .flex()
                .flex_col()
                // Primary Workspace navigation with active accent pills.
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .px_2()
                        .pt_3()
                        .gap_1()
                        .child(section_label(t!("sidebar.section_workspace").to_string()))
                        .children(SidebarItem::all().map(|item| {
                            render_nav_item(item, item == selected, show, handle)
                        })),
                )
                // Secondary Quick Launch shortcuts.
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .px_2()
                        .pt_5()
                        .gap_0p5()
                        .child(section_label(t!("sidebar.section_quick_launch").to_string()))
                        .child(render_action_row(
                            "sidebar-quick-local-term",
                            "icons/square-terminal.svg",
                            term_green(),
                            t!("sidebar.local_terminal").to_string(),
                            None,
                            move |_e, _w, cx| {
                                h_term.update(cx, |app, cx| {
                                    app.add_tab(cx);
                                });
                            },
                        ))
                        .child(render_action_row(
                            "sidebar-quick-sftp",
                            "icons/folder.svg",
                            term_blue(),
                            t!("sidebar.sftp_browser").to_string(),
                            None,
                            move |_e, _w, cx| {
                                h_sftp.update(cx, |app, cx| {
                                    app.activate_tab(1);
                                    cx.notify();
                                });
                            },
                        )),
                )
                // Flexible airy spacer anchoring utility links at the bottom.
                .child(div().flex_1())
                // Bottom utility footer: Settings & About + version tag.
                .child(
                    div()
                        .px_2()
                        .py_2()
                        .border_t_1()
                        .border_color(rgb(border()))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(render_action_row(
                            "sidebar-footer-settings",
                            "icons/settings.svg",
                            text_muted(),
                            t!("sidebar.settings").to_string(),
                            None,
                            |_e, _w, cx| {
                                AppState::focus_or_open(AuxWindowKind::Settings, cx);
                            },
                        ))
                        .child(render_action_row(
                            "sidebar-footer-about",
                            "icons/info.svg",
                            text_muted(),
                            t!("sidebar.about").to_string(),
                            Some(format!("v{}", env!("CARGO_PKG_VERSION"))),
                            |_e, _w, cx| {
                                AppState::focus_or_open(AuxWindowKind::About, cx);
                            },
                        )),
                ),
        )
}
