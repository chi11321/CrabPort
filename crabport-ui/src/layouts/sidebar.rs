use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::app::SidebarItem;
use crate::color::*;
use crate::components::button::Button;
use crate::motion::{SPRING_SMOOTH, content_follow, duration_drawer};

pub fn render_sidebar(
    selected: SidebarItem,
    show: bool,
    handle: &Entity<crate::app::CrabportApp>,
) -> impl IntoElement {
    div()
        .id("sidebar-container")
        .h_full()
        .flex_shrink_0()
        .overflow_x_hidden()
        .w(px(180.0))
        .with_transition("sidebar-container")
        .transition_when_else(
            show,
            duration_drawer(),
            SPRING_SMOOTH,
            |el| el.w(px(180.0)),
            |el| el.w_0(),
        )
        .child(
            div()
                .h_full()
                .border_r_1()
                .border_color(rgb(border()))
                .bg(sidebar_bg_color())
                .flex()
                .flex_col()
                // macOS reserves the top 44px for the native traffic lights;
                // on Windows/Linux the brand header sits flush at the top at
                // exact 44px height (`h_11`) so its bottom border forms one
                // continuous hairline with the top tab bar.
                .when_else(
                    cfg!(target_os = "macos"),
                    |el| el.pt(px(44.0)),
                    |el| {
                        el.child(content_follow(
                            "sidebar-wordmark-fade",
                            show,
                            px(-2.0),
                            div(),
                            wordmark_header(),
                        ))
                    },
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .px_2()
                        .pt_2()
                        .gap_1()
                        .children(SidebarItem::all().map(|item| {
                            let is_selected = item == selected;
                            let h = handle.clone();
                            Button::new(ElementId::Name(format!("sidebar-{item:?}").into()))
                                .tab()
                                // Overide the .tab() default bg with the vibrancy-aware color:
                                // fully transparent on macOS so the sidebar 毛玻璃 reads
                                // through the button; hover / selected keep their colors.
                                .bg(tab_btn_bg_color())
                                .bg_selected(surface_active())
                                .selected(is_selected)
                                .icon(item.icon())
                                .child(content_follow(
                                    ElementId::Name(format!("sidebar-label-{item:?}").into()),
                                    show,
                                    px(0.0),
                                    div().whitespace_nowrap(),
                                    item.label(),
                                ))
                                .on_click(move |_e, _w, cx| {
                                    h.update(cx, |app, _| {
                                        app.sidebar_item = item;
                                    });
                                })
                                .h_8()
                                .border_0()
                                .px_2p5()
                                .text_sm()
                        })),
                ),
        )
}

/// Compact app brand header at the top of the sidebar (Windows/Linux only).
///
/// Exact 44px height (`h_11`) + `border_b_1()` so its bottom hairline aligns
/// pixel-for-pixel with the top tab bar, showing the real app icon (`img`) +
/// crisp `CrabPort` title, and doubling as a native window-drag region.
fn wordmark_header() -> impl IntoElement {
    div()
        .id("sidebar-wordmark")
        .w_full()
        .h_11()
        .px_3()
        .border_b_1()
        .border_color(rgb(border()))
        .flex()
        .items_center()
        .gap_2()
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, window, _cx| {
            crate::components::window_controls::start_window_move(window);
        })
        .on_mouse_up(MouseButton::Left, |event: &MouseUpEvent, window, _| {
            if event.click_count == 2 {
                crate::components::window_controls::toggle_maximize(window);
            }
        })
        .when(cfg!(not(target_os = "macos")), |el| {
            el.window_control_area(WindowControlArea::Drag).occlude()
        })
        .child(
            img("app-icon.png")
                .size(px(20.0))
                .rounded(px(5.0))
                .flex_shrink_0(),
        )
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(text_primary()))
                .whitespace_nowrap()
                .child("CrabPort"),
        )
}
