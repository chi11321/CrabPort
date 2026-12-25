use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::app::{CrabportApp, Tab, TabKind};
use crate::color::*;
use crate::components::button::Button;
use crate::components::window_controls::{HAS_CLIENT_CONTROLS, WindowControls};
use crate::motion::{EASE_LINEAR, duration_base};

pub fn render_tab_bar(
    handle: &Entity<CrabportApp>,
    tabs: &[Tab],
    active_tab_id: u64,
    is_home: bool,
    on_close: Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    let h = handle.clone();

    // On macOS the transparent titlebar reveals the native traffic-light
    // buttons at the top-left; we reserve left padding so the tabs don't sit
    // under them. The reserved space animates between a narrow (home view) and
    // wide (terminal view) value so tabs slide smoothly when switching contexts.
    // On Windows/Linux there are no native traffic lights overlapping the tab
    // bar, so no left padding reservation is needed — tabs start flush at the
    // left edge, and the terminal view needs no x-axis space reservation.
    let pad_narrow = if cfg!(target_os = "macos") {
        px(4.)
    } else {
        px(0.)
    };
    let pad_wide = if cfg!(target_os = "macos") {
        px(80.)
    } else {
        px(0.)
    };

    // Width reserved on the right edge for the `+` button (and, on non-macOS,
    // the 5 window control buttons: About, Settings, Min, Max, Close).
    let right_reserve = if HAS_CLIENT_CONTROLS {
        // 6 buttons (w_9 = 36px each) + 5 gaps (4px) + right padding (8px)
        px(36.0 * 6.0 + 4.0 * 5.0 + 8.0)
    } else {
        // + button (w_9 = 36px) + gap + right padding
        px(36.0 + 4.0 + 8.0)
    };

    div()
        .id("tabbar")
        .w_full()
        .h_11()
        .bg(rgb(bg_tab_bar()))
        .border_b_1()
        .border_color(rgb(border()))
        .relative()
        .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, window, _cx| {
            // Cross-platform: on Linux this fires `_NET_WM_MOVERESIZE` /
            // `xdg_toplevel._move`; on macOS/Windows it's a no-op (those
            // platforms handle drag natively — see the doc comment in
            // `window_controls::start_window_move`).
            crate::components::window_controls::start_window_move(window);
        })
        .on_mouse_up(MouseButton::Left, |event: &MouseUpEvent, window, _| {
            if event.click_count == 2 {
                // Cross-platform: macOS delegates to `titlebar_double_click`
                // (respects `AppleActionOnDoubleClick`), Windows/Linux use
                // our explicit maximize/restore toggle. See the doc comment
                // in `window_controls::toggle_maximize`.
                crate::components::window_controls::toggle_maximize(window);
            }
        })
        // Note: on Windows/Linux we do NOT register `WindowControlArea::Drag`
        // on the outer `#tabbar` container itself. In GPUI 0.3,
        // `on_hit_test_window_control` scans `window_control_hitboxes` in
        // paint order (parent first) against `mouse_hit_test.ids`; placing
        // `Drag` on the parent would either swallow tab clicks (if tabs use
        // `block_mouse_except_scroll`) or block wheel scrolling over tabs (if
        // tabs use `occlude`). Instead, the trailing `flex_1` spacer inside
        // `#tabbar-scroll` registers `WindowControlArea::Drag` + `.occlude()`,
        // so empty tab-bar space drags natively while tabs stay both
        // clickable and wheel-scrollable.
        // --- Scrollable tabs layer -----------------------------------------
        // Occupies the full tab-bar width but is inset on the right by
        // `right_reserve` so its scrollable content never slides under the
        // pinned `+` / window-control buttons. On macOS it is also inset on
        // the left (animated) to clear the traffic lights.
        //
        // `overflow_x_scroll` enables horizontal scrolling; GPUI's default
        // `restrict_scroll_to_axis: false` means a vertical mouse-wheel delta
        // is automatically translated into horizontal scroll when only the x
        // axis is scrollable, so the user gets horizontal scrolling without
        // holding Shift. `overflow_y_hidden` clips any vertical overflow
        // (e.g. tab close-button hit areas) without enabling y-axis scroll.
        .child(
            div()
                .id("tabbar-scroll")
                .absolute()
                .top_0()
                .bottom_0()
                .right(right_reserve)
                .flex()
                .items_center()
                .gap_1()
                .py_1()
                .pl_1()
                .pr_2()
                .overflow_x_scroll()
                .overflow_y_hidden()
                // Animate the left inset (not padding) between a narrow
                // (home view) and wide (terminal view) value so tabs clear the
                // macOS traffic lights. Using `left` (inset) rather than `pl`
                // (padding) keeps the reserved space *outside* the scroll
                // viewport, so scrolling the tabs to the right never reveals
                // content bleeding through the left gutter. On non-macOS
                // both values are 0, so no left inset is reserved.
                .with_transition("tabbar-scroll")
                .transition_when_else(
                    is_home,
                    duration_base(),
                    EASE_LINEAR,
                    move |el| el.left(pad_narrow),
                    move |el| el.left(pad_wide),
                )
                .children(tabs.iter().map(|tab| {
                    let is_active = tab.id == active_tab_id;
                    let is_home_tab = tab.kind == TabKind::Home;
                    let h2 = handle.clone();
                    let tab_id = tab.id;
                    let wrapper_id = ElementId::Name(format!("tab-wrapper-{}", tab.id).into());
                    let on_close = on_close.clone();
                    let tab_icon = match tab.kind {
                        TabKind::Home => "icons/monitor-cloud.svg",
                        TabKind::Sftp => "icons/folder.svg",
                        TabKind::Terminal => "icons/square-terminal.svg",
                    };
                    // Ghostty-style stable tab widths: no resizing jump when
                    // switching between tabs.
                    let tab_width = match tab.kind {
                        TabKind::Home | TabKind::Sftp => px(104.0),
                        TabKind::Terminal => px(164.0),
                    };
                    div()
                        .id(wrapper_id)
                        .relative()
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .w(tab_width)
                        .child({
                            let mut btn =
                                Button::new(ElementId::Name(format!("tab-{}", tab.id).into()))
                                    .tab()
                                    .selected(is_active)
                                    .icon(tab_icon)
                                    .bg_selected(bg_base())
                                    .child(tab.title.clone())
                                    .h_8()
                                    .w_full()
                                    .when_else(
                                        is_active,
                                        |b| b.border_1().border_color(border()),
                                        |b| b.border_0(),
                                    )
                                    .px_2p5()
                                    .text_xs()
                                    .on_click(move |_e, _w, cx| {
                                        h2.update(cx, |app, _| {
                                            app.activate_tab(tab_id);
                                        });
                                    });
                            if !is_home_tab && tab.kind != TabKind::Sftp {
                                let tab_id = tab.id;
                                let on_close = on_close.clone();
                                btn = btn.on_close(move |w, cx| {
                                    on_close(tab_id, w, cx);
                                });
                            }
                            btn
                        })
                }))
                // Empty trailing drag strip inside the tab bar so the user
                // can drag / double-click-maximize from the blank space after
                // the tabs without sitting behind the tab chips themselves.
                .when(cfg!(not(target_os = "macos")), |el| {
                    el.child(
                        div()
                            .id("tabbar-drag-spacer")
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .window_control_area(WindowControlArea::Drag)
                            .occlude()
                            .on_mouse_down(
                                MouseButton::Left,
                                move |_: &MouseDownEvent, window, _cx| {
                                    crate::components::window_controls::start_window_move(window);
                                },
                            )
                            .on_mouse_up(MouseButton::Left, |event: &MouseUpEvent, window, _| {
                                if event.click_count == 2 {
                                    crate::components::window_controls::toggle_maximize(window);
                                }
                            }),
                    )
                }),
        )
        // --- Pinned right layer --------------------------------------------
        // `+` button and (on Windows/Linux) window controls, absolutely
        // positioned at the right edge on a higher paint layer than the
        // scrollable tabs, so they are always visible regardless of scroll
        // position.
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center()
                .gap_1()
                .pr_1()
                .py_1()
                .bg(rgb(bg_tab_bar()))
                .child(
                    Button::new("tab-add")
                        .tab()
                        .centered(true)
                        .child(
                            svg()
                                .path("icons/plus.svg")
                                .size_4()
                                .text_color(rgb(text_muted())),
                        )
                        .h_9()
                        .w_9()
                        .border_0()
                        .px_0()
                        .text_sm()
                        // Block the tab-bar drag region beneath the `+`
                        // button so clicking it opens the command palette
                        // instead of starting a window drag on Windows/Linux.
                        .occlude_mouse()
                        .on_click(move |_e, w, cx| {
                            h.update(cx, |app, cx| {
                                let cmd = app.app_ctx.command_palette.clone();
                                cmd.update(cx, |cmd, cx| {
                                    cmd.open(w, cx);
                                });
                                cx.notify();
                            });
                        }),
                )
                .when(HAS_CLIENT_CONTROLS, |el| {
                    el.child(WindowControls::new("main").with_aux_buttons(true))
                }),
        )
}
