use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::transition::Transition as _;

use crate::app::{CrabportApp, Tab, TabKind};
use crate::color::*;
use crate::components::button::Button;
use crate::components::window_controls::{HAS_CLIENT_CONTROLS, WindowControls};
use crate::motion::{EASE_OUT, RADIUS_MD, SPRING_TACTILE, duration_base, duration_moderate};
use crate::views::terminal::split::SplitDir;

/// Drag payload for dragging a terminal tab chip onto another terminal tab
/// chip or onto any edge (top/bottom/left/right) of a terminal pane to merge
/// them into a single split window.
#[derive(Clone, Debug)]
pub(crate) struct TabDragValue {
    pub tab_id: u64,
    pub title: SharedString,
}

impl Render for TabDragValue {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .rounded(RADIUS_MD)
            .bg(rgb(surface_active()))
            .border_1()
            .border_color(rgb(input_border_focused()))
            .shadow_md()
            .child(
                svg()
                    .path("icons/square-terminal.svg")
                    .size(px(13.0))
                    .text_color(rgb(text_primary())),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(text_primary()))
                    .child(self.title.clone()),
            )
    }
}

#[derive(Clone)]
struct TabSlot {
    id: u64,
    kind: TabKind,
    title: SharedString,
    exiting: bool,
    from: f32,
    to: f32,
    cur: f32,
    start_at: Instant,
    duration: Duration,
    running: bool,
}

#[derive(Default)]
struct AnimatedTabStripState {
    initialized: bool,
    slots: Vec<TabSlot>,
}

impl AnimatedTabStripState {
    /// Reconcile the live scrollable tabs against the animated slot list and
    /// advance any running enter/exit transitions.
    ///
    /// Returns `true` if at least one tab is still animating and needs another
    /// animation frame.
    fn sync_and_step(
        &mut self,
        live_tabs: &[Tab],
        now: Instant,
        enter_duration: Duration,
        exit_duration: Duration,
    ) -> bool {
        let animate = !enter_duration.is_zero() && !exit_duration.is_zero();

        if !self.initialized {
            self.initialized = true;
            self.slots = live_tabs
                .iter()
                .map(|tab| TabSlot {
                    id: tab.id,
                    kind: tab.kind,
                    title: tab.title.clone().into(),
                    exiting: false,
                    from: 1.0,
                    to: 1.0,
                    cur: 1.0,
                    start_at: now,
                    duration: Duration::ZERO,
                    running: false,
                })
                .collect();
            return false;
        }

        // 1. Advance existing transitions first so reversals capture exact `cur`.
        for slot in &mut self.slots {
            if !slot.running {
                continue;
            }
            if !animate || slot.duration.is_zero() {
                slot.cur = slot.to;
                slot.running = false;
                continue;
            }
            let elapsed = now.saturating_duration_since(slot.start_at);
            let (raw, finished) = if slot.exiting {
                let r = EASE_OUT.run(slot.start_at, slot.duration);
                (r, EASE_OUT.is_finished(slot.start_at, slot.duration) || elapsed >= slot.duration)
            } else {
                let r = SPRING_TACTILE.run(slot.start_at, slot.duration);
                (r, SPRING_TACTILE.is_finished(slot.start_at, slot.duration))
            };
            if finished {
                slot.cur = slot.to;
                slot.running = false;
            } else {
                slot.cur = slot.from + (slot.to - slot.from) * raw;
            }
        }

        // 2. Mark removed tabs as exiting (or drop immediately when animations are off).
        for slot in &mut self.slots {
            if let Some(live) = live_tabs.iter().find(|t| t.id == slot.id) {
                slot.title = live.title.clone().into();
                slot.kind = live.kind;
                if slot.exiting {
                    slot.exiting = false;
                    slot.from = slot.cur;
                    slot.to = 1.0;
                    slot.start_at = now;
                    slot.duration = enter_duration;
                    slot.running = animate;
                    if !animate {
                        slot.cur = 1.0;
                    }
                }
            } else if !slot.exiting {
                slot.exiting = true;
                slot.from = slot.cur;
                slot.to = 0.0;
                slot.start_at = now;
                slot.duration = exit_duration;
                slot.running = animate;
                if !animate {
                    slot.cur = 0.0;
                }
            }
        }

        // 3. Insert newly created tabs at their live order position.
        for (live_idx, tab) in live_tabs.iter().enumerate() {
            if self.slots.iter().any(|s| s.id == tab.id) {
                continue;
            }
            let insert_at = if live_idx == 0 {
                0
            } else {
                let prev_id = live_tabs[live_idx - 1].id;
                self.slots
                    .iter()
                    .position(|s| s.id == prev_id)
                    .map(|p| p + 1)
                    .unwrap_or(self.slots.len())
            };
            self.slots.insert(
                insert_at,
                TabSlot {
                    id: tab.id,
                    kind: tab.kind,
                    title: tab.title.clone().into(),
                    exiting: false,
                    from: 0.0,
                    to: 1.0,
                    cur: if animate { 0.0 } else { 1.0 },
                    start_at: now,
                    duration: enter_duration,
                    running: animate,
                },
            );
        }

        // 4. Prune tabs whose exit animation has finished.
        self.slots.retain(|slot| !(slot.exiting && !slot.running));

        self.slots.iter().any(|s| s.running)
    }
}

#[derive(IntoElement)]
struct AnimatedScrollTabs {
    tabs: Vec<Tab>,
    active_tab_id: u64,
    handle: Entity<CrabportApp>,
    on_close: Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
}

impl RenderOnce for AnimatedScrollTabs {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(
            ElementId::Name("tabbar-animated-slots".into()),
            cx,
            |_, _| AnimatedTabStripState::default(),
        );
        let now = Instant::now();
        let enter_dur = duration_moderate();
        let exit_dur = duration_base();
        let (slots, animating) = state.update(cx, |s, _| {
            let anim = s.sync_and_step(&self.tabs, now, enter_dur, exit_dur);
            (s.slots.clone(), anim)
        });
        if animating {
            window.request_animation_frame();
        }

        div()
            .id("tabbar-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .pr_2()
            .overflow_x_scroll()
            .overflow_y_hidden()
            .children(slots.into_iter().map(|slot| {
                let is_active = !slot.exiting && slot.id == self.active_tab_id;
                render_animated_tab_slot(&slot, is_active, &self.handle, &self.on_close)
            }))
            // Empty trailing drag strip inside the tab bar so the user
            // can drag / double-click-maximize from the blank space after
            // the tabs without sitting behind the tab chips themselves.
            .child(
                div()
                    .id("tabbar-drag-spacer")
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .window_control_area(WindowControlArea::Drag)
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        move |_: &MouseDownEvent, window, cx| {
                            crate::components::window_controls::start_window_move(window);
                            cx.stop_propagation();
                        },
                    )
                    .on_mouse_up(MouseButton::Left, |event: &MouseUpEvent, window, cx| {
                        if event.click_count == 2 {
                            crate::components::window_controls::toggle_maximize(window);
                        }
                        cx.stop_propagation();
                    }),
            )
    }
}

fn tab_base_width(kind: TabKind) -> f32 {
    match kind {
        TabKind::Home => 98.0,
        TabKind::Sftp => 100.0,
        TabKind::Terminal => 168.0,
    }
}

fn render_animated_tab_slot(
    slot: &TabSlot,
    is_active: bool,
    handle: &Entity<CrabportApp>,
    on_close: &Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
) -> impl IntoElement + use<> {
    let base_w = tab_base_width(slot.kind);
    let p = slot.cur;
    let p_clamped = p.clamp(0.0, 1.0);
    // Allow subtle spring overshoot on width while clamping opacity & gap.
    let anim_w = (base_w * p.clamp(0.0, 1.04)).max(0.0);
    let anim_mr = 4.0 * p_clamped;
    let y_offset = (1.0 - p_clamped) * 3.0;

    let tab_icon = match slot.kind {
        TabKind::Home => "icons/house.svg",
        TabKind::Sftp => "icons/folder.svg",
        TabKind::Terminal => "icons/square-terminal.svg",
    };

    let tab_id = slot.id;
    let wrapper_id = ElementId::Name(format!("tab-wrapper-{tab_id}").into());
    let inactive_border = ((bg_tab_bar() & 0x00FF_FFFF) << 8) | 0x00;
    let mut btn = Button::new(ElementId::Name(format!("tab-{tab_id}").into()))
        .tab()
        .selected(is_active)
        .icon(tab_icon)
        .bg_selected(surface_active())
        .child(slot.title.clone())
        .h_8()
        .w(px(base_w))
        .border_1()
        .border_color(if is_active {
            input_border_hover()
        } else {
            inactive_border
        })
        .when(is_active, |b| b.font_weight(FontWeight::MEDIUM))
        .px_2p5()
        .text_xs();

    if !slot.exiting {
        let h2 = handle.clone();
        btn = btn.on_click(move |_e, _w, cx| {
            h2.update(cx, |app, _| {
                app.activate_tab(tab_id);
            });
        });
        if slot.kind != TabKind::Home && slot.kind != TabKind::Sftp {
            let on_close = on_close.clone();
            btn = btn.on_close(move |w, cx| {
                on_close(tab_id, w, cx);
            });
        }
    }

    let drag_id = ElementId::Name(format!("tab-drag-{tab_id}").into());
    let mut inner = div().id(drag_id).flex().items_center().child(btn);

    if !slot.exiting && slot.kind == TabKind::Terminal {
        let drag_val = TabDragValue {
            tab_id,
            title: slot.title.clone(),
        };
        let handle_for_drop = handle.clone();
        let handle_for_menu = handle.clone();
        inner = inner
            .on_drag(drag_val, |v, _offset, _w, cx| cx.new(|_| v.clone()))
            .on_drop::<TabDragValue>(move |drag, _w, cx| {
                if drag.tab_id != tab_id {
                    handle_for_drop.update(cx, |app, cx| {
                        app.merge_tab_into(drag.tab_id, tab_id, SplitDir::Vertical, cx);
                    });
                }
            })
            .on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _w, cx| {
                let pos = event.position;
                handle_for_menu.update(cx, |app, cx| {
                    app.show_tab_context_menu(tab_id, pos, cx);
                });
                cx.stop_propagation();
            });
    }

    // Outer wrapper stops Left mouse-down/up propagation AFTER the child's
    // `Button` click and `on_drag` listeners have run in Bubble phase, so
    // clicking, double-clicking, or dragging a tab chip never bubbles up to
    // `#tabbar` to trigger a window drag or titlebar maximize.
    div()
        .id(wrapper_id)
        .relative()
        .top(px(y_offset))
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(px(anim_w))
        .mr(px(anim_mr))
        .overflow_hidden()
        .opacity(p_clamped)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(inner)
}

/// Render one tab chip with clear, restrained active-vs-inactive contrast:
/// - Active: elevated `surface_active()` fill, bright `text_primary()` label &
///   icon, and a crisp hairline border.
/// - Inactive: sits flush on `bg_tab_bar()` with muted text/icon so the active
///   tab stands out cleanly without loud accents.
fn render_tab_chip(
    tab: &Tab,
    is_active: bool,
    handle: &Entity<CrabportApp>,
    on_close: &Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    let is_home_tab = tab.kind == TabKind::Home;
    let h2 = handle.clone();
    let tab_id = tab.id;
    let wrapper_id = ElementId::Name(format!("tab-wrapper-{}", tab.id).into());
    let tab_icon = match tab.kind {
        TabKind::Home => "icons/house.svg",
        TabKind::Sftp => "icons/folder.svg",
        TabKind::Terminal => "icons/square-terminal.svg",
    };
    let tab_width = match tab.kind {
        TabKind::Home => px(98.0),
        TabKind::Sftp => px(100.0),
        TabKind::Terminal => px(168.0),
    };

    let inactive_border = ((bg_tab_bar() & 0x00FF_FFFF) << 8) | 0x00;
    let mut btn = Button::new(ElementId::Name(format!("tab-{}", tab.id).into()))
        .tab()
        .selected(is_active)
        .icon(tab_icon)
        .bg_selected(surface_active())
        .child(tab.title.clone())
        .h_8()
        .w_full()
        .border_1()
        .border_color(if is_active {
            input_border_hover()
        } else {
            inactive_border
        })
        .when(is_active, |b| b.font_weight(FontWeight::MEDIUM))
        .px_2p5()
        .text_xs()
        .on_click(move |_e, _w, cx| {
            h2.update(cx, |app, _| {
                app.activate_tab(tab_id);
            });
        });

    if !is_home_tab && tab.kind != TabKind::Sftp {
        let on_close = on_close.clone();
        btn = btn.on_close(move |w, cx| {
            on_close(tab_id, w, cx);
        });
    }

    div()
        .id(wrapper_id)
        .relative()
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(tab_width)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(btn)
}

pub fn render_tab_bar(
    handle: &Entity<CrabportApp>,
    tabs: &[Tab],
    active_tab_id: u64,
    on_close: Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    let h = handle.clone();

    // The tab bar spans the full window width at the top of the app chrome:
    // - On macOS, Home sits statically right next to the native traffic lights
    //   (`left = 78px`) so switching between Home and Terminal/SFTP tabs never
    //   slides the tab strip.
    // - On Windows/Linux, a compact CrabPort brand icon sits flush at the far
    //   left with Home directly beside it, also completely stationary.
    let left_inset = if cfg!(target_os = "macos") {
        px(78.0)
    } else {
        px(0.0)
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
        .flex_shrink_0()
        .bg(bg_tab_bar_rgba())
        .border_b_1()
        .border_color(border_rgba())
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
        // --- Tabs strip: pinned Home on the far left + scrollable tabs ------
        // Outer strip animates left inset on macOS to clear traffic lights and
        // is inset on the right by `right_reserve` to clear `+` and window
        // controls. Inside it, the Home tab is pinned flush-left outside the
        // horizontal scroll viewport so it stays reachable no matter how many
        // terminal tabs are open.
        .child({
            let home_tab = tabs.iter().find(|t| t.kind == TabKind::Home);
            let scroll_tabs: Vec<Tab> = tabs
                .iter()
                .filter(|t| t.kind != TabKind::Home)
                .cloned()
                .collect();

            div()
                .id("tabbar-strip")
                .absolute()
                .top_0()
                .bottom_0()
                .left(left_inset)
                .right(right_reserve)
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .py_1()
                .pl_1()
                // Compact brand logo on Windows/Linux pinned right before Home.
                .when(cfg!(not(target_os = "macos")), |el| {
                    el.child(
                        div()
                            .id("tabbar-brand-logo")
                            .h_full()
                            .pl_2()
                            .pr_1p5()
                            .flex()
                            .items_center()
                            .flex_shrink_0()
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
                            })
                            .child(
                                img("app-icon.png")
                                    .size(px(20.0))
                                    .rounded(px(5.0))
                                    .flex_shrink_0(),
                            ),
                    )
                })
                // Always-left pinned Home tab + subtle vertical separator.
                .when_some(home_tab, |el, tab| {
                    let is_active = tab.id == active_tab_id;
                    el.child(render_tab_chip(tab, is_active, handle, &on_close))
                        .child(
                            div()
                                .w_px()
                                .h(px(16.0))
                                .mx_0p5()
                                .flex_shrink_0()
                                .bg(rgb(border())),
                        )
                })
                // Horizontally scrollable non-Home tabs with spring enter /
                // smooth collapse-out close animations + trailing drag strip.
                .child(AnimatedScrollTabs {
                    tabs: scroll_tabs,
                    active_tab_id,
                    handle: handle.clone(),
                    on_close: on_close.clone(),
                })
        })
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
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
