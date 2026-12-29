//! Floating disk-usage popover anchored to the bottom terminal toolbar's disk
//! chip.
//!
//! Shows the aggregated (summed) usage across all real volumes alongside every
//! individual disk / mount point with its own pressure-colored usage bar.
//! Clicking "All Disks" (the default) or any individual volume pins that view
//! to the toolbar chip for the current tab; clicking outside or re-clicking the
//! chip dismisses the popover with a `preset::pop` spring animation.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::preset::pop::{PopConfig, PopTarget, PopTransitionExt, record_pop_origin};
use rust_i18n::t;

use crabport_terminal::terminal::{DiskEntry, DiskStats};

use crate::app::CrabportApp;
use crate::color::*;
use crate::components::list_row::mono_font;
use crate::components::scroll::ScrollbarOverlay;
use crate::layouts::toolbar::human_bytes;
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_LG, RADIUS_SM, SPRING_POPOVER, SPRING_TACTILE,
    duration_base, duration_moderate, speed_multiplier,
};
use crate::views::terminal::toolbar::disk_pressure_color;

const PANEL_W: f32 = 328.0;
const MAX_PANEL_H: f32 = 360.0;
const HEADER_H: f32 = 34.0;
const ROW_H: f32 = 50.0;
const DIVIDER_H: f32 = 9.0;
const LIST_PAD_Y: f32 = 8.0;
const DISMISS_MS: u64 = 240;

const POPOVER_ID: &str = "toolbar-disk-popover";

/// Global controller for the toolbar's multi-disk usage popover.
///
/// Held in [`crate::app::context::AppCtx`] and rendered at the app root so the
/// floating panel can escape the toolbar's `overflow_hidden` strip.
pub struct DiskPopover {
    app: WeakEntity<CrabportApp>,
    anchor: Option<Point<Pixels>>,
    open: bool,
    generation: u64,
    tab_id: u64,
    disk: Option<DiskStats>,
    /// Per-tab pinned mount point. `None` (absent or `Some(None)`) means the
    /// toolbar chip displays the aggregated sum across all disks (the default).
    selected_mounts: HashMap<u64, Option<String>>,
    scroll_handle: ScrollHandle,
}

impl DiskPopover {
    pub fn new(app: WeakEntity<CrabportApp>) -> Self {
        Self {
            app,
            anchor: None,
            open: false,
            generation: 0,
            tab_id: 0,
            disk: None,
            selected_mounts: HashMap::new(),
            scroll_handle: ScrollHandle::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// True while the popover is visible or playing its shrink-out dismiss.
    pub fn is_mounted(&self) -> bool {
        self.anchor.is_some()
    }

    /// Pinned mount point for `tab_id`, or `None` for the default aggregated
    /// total across all disks.
    pub fn selected_mount(&self, tab_id: u64) -> Option<String> {
        self.selected_mounts.get(&tab_id).and_then(|m| m.clone())
    }

    /// Toggle the popover open/closed at `anchor` (window-relative).
    pub fn toggle(
        &mut self,
        anchor: Point<Pixels>,
        tab_id: u64,
        disk: Option<DiskStats>,
        cx: &mut Context<Self>,
    ) {
        if self.open {
            self.hide(cx);
        } else {
            self.show(anchor, tab_id, disk, cx);
        }
    }

    /// Open the popover anchored at `anchor` with the given tab's disk stats.
    pub fn show(
        &mut self,
        anchor: Point<Pixels>,
        tab_id: u64,
        disk: Option<DiskStats>,
        cx: &mut Context<Self>,
    ) {
        if disk.is_none() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.anchor = Some(anchor);
        self.tab_id = tab_id;
        self.disk = disk;
        self.open = true;
        record_pop_origin(POPOVER_ID, anchor);
        cx.notify();
    }

    /// Begin the spring shrink-out dismiss animation.
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let dismiss_gen = self.generation;
        self.open = false;
        cx.notify();

        let dismiss_ms = ((DISMISS_MS as f32) * speed_multiplier()).round().max(40.0) as u64;
        let entity = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            smol::Timer::after(std::time::Duration::from_millis(dismiss_ms)).await;
            let _ = entity.update(cx, |this, cx| {
                if this.generation == dismiss_gen {
                    this.anchor = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Keep the open popover's live metrics in sync with the active tab.
    /// Automatically closes the popover if the user switches tabs or the tab
    /// no longer reports disk stats.
    pub fn sync(&mut self, tab_id: u64, disk: Option<DiskStats>, cx: &mut Context<Self>) {
        if !self.is_mounted() {
            return;
        }
        if self.open && (tab_id != self.tab_id || disk.is_none()) {
            self.hide(cx);
            return;
        }
        if tab_id == self.tab_id && self.disk != disk {
            self.disk = disk;
            cx.notify();
        }
    }

    fn select_mount(&mut self, mount: Option<String>, cx: &mut Context<Self>) {
        self.selected_mounts.insert(self.tab_id, mount);
        cx.notify();
        let _ = self.app.update(cx, |_, cx| cx.notify());
    }
}

/// Animated active left accent pill for a disk row, matching the sidebar's
/// `ActiveNavPill` spring expansion from the vertical center.
#[derive(IntoElement)]
struct ActiveDiskPill {
    id: ElementId,
    active: bool,
}

impl RenderOnce for ActiveDiskPill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sample = Presence::new(self.id, self.active, duration_moderate(), SPRING_TACTILE)
            .sample(window, cx);
        if !sample.is_mounted() {
            return div().absolute().size_0().into_any_element();
        }
        let p = sample.progress;
        let h = (26.0 * p).max(2.0);
        // Inner height of the 1px-bordered row is `ROW_H - 2.0`.
        let inner_h = ROW_H - 2.0;
        div()
            .absolute()
            .left(px(1.0))
            .top(px((inner_h - h) * 0.5))
            .w(px(3.0))
            .h(px(h))
            .rounded_full()
            .bg(rgb(term_blue()))
            .opacity(p)
            .into_any_element()
    }
}

fn format_ratio(used: u64, total: u64) -> String {
    let (u_val, u_unit) = human_bytes(used);
    let (t_val, t_unit) = human_bytes(total);
    format!("{:.1}{} / {:.1}{}", u_val, u_unit, t_val, t_unit)
}

fn render_disk_row(
    id: ElementId,
    primary_label: String,
    secondary_label: Option<String>,
    used: u64,
    total: u64,
    selected: bool,
    selectable: bool,
    on_select: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    let ratio = if total > 0 {
        (used as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pct = (ratio * 100.0).round() as u32;
    let fill_color = disk_pressure_color(ratio);
    let pct_color = if ratio >= 0.70 {
        fill_color
    } else {
        text_primary()
    };

    let is_active = selected && selectable;
    let pill_id = ElementId::NamedChild(id.clone().into(), "__pill".into());

    let unselected_bg = rgba((btn_bg_hover() << 8) | 0x00);
    let selected_bg = rgba((term_blue() << 8) | 0x1A);
    let unselected_hover_bg = rgba((btn_bg_hover() << 8) | 0xD8);
    let selected_hover_bg = rgba((term_blue() << 8) | 0x30);

    let unselected_border = rgba((border() << 8) | 0x00);
    let selected_border = rgba((term_blue() << 8) | 0x33);
    let unselected_hover_border = rgba((border() << 8) | 0xCC);
    let selected_hover_border = rgba((term_blue() << 8) | 0x66);

    let row = div()
        .id(id.clone())
        .relative()
        .w_full()
        .h(px(ROW_H))
        .px_3()
        .py_1p5()
        .rounded(RADIUS_SM)
        .border_1()
        .border_color(if is_active {
            selected_border
        } else {
            unselected_border
        })
        .bg(if is_active {
            selected_bg
        } else {
            unselected_bg
        })
        .flex()
        .flex_col()
        .justify_center()
        .gap_1p5()
        .when(selectable, |el| el.cursor_pointer())
        // Left accent pill: spring-animated from vertical center, matching
        // sidebar's `ActiveNavPill` (absolute so zero horizontal shift).
        .child(ActiveDiskPill {
            id: pill_id,
            active: is_active,
        })
        // Top line: mount point / name on left, ratio + % on right.
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap_1p5()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono_font())
                                .font_weight(if selected && selectable {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(rgb(text_primary()))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(primary_label),
                        )
                        .when_some(secondary_label, |el, sub| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .font_family(mono_font())
                                    .text_color(rgb(text_muted()))
                                    .opacity(0.7)
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(sub),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_baseline()
                        .gap_2()
                        .flex_shrink_0()
                        .font_family(mono_font())
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(text_muted()))
                                .whitespace_nowrap()
                                .child(format_ratio(used, total)),
                        )
                        .child(
                            div()
                                .w(px(32.0))
                                .text_right()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(pct_color))
                                .whitespace_nowrap()
                                .child(format!("{}%", pct)),
                        ),
                ),
        )
        // Bottom line: full-width pressure bar.
        .child(
            div()
                .w_full()
                .h(px(4.0))
                .rounded_full()
                .bg(rgb(border()))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(ratio as f32))
                        .rounded_full()
                        .bg(rgb(fill_color)),
                ),
        );

    let mut animated = row.with_transition(id);
    if selectable && let Some(cb) = on_select {
        animated = animated.on_click(cb);
    }
    animated
        .transition_when_else(
            is_active,
            duration_moderate(),
            EASE_FLUID,
            move |el| el.bg(selected_bg).border_color(selected_border),
            move |el| el.bg(unselected_bg).border_color(unselected_border),
        )
        .transition_on_hover(duration_moderate(), EASE_FLUID, move |hovered, el| {
            if is_active {
                if *hovered {
                    el.bg(selected_hover_bg).border_color(selected_hover_border)
                } else {
                    el.bg(selected_bg).border_color(selected_border)
                }
            } else if *hovered {
                el.bg(unselected_hover_bg)
                    .border_color(unselected_hover_border)
            } else {
                el.bg(unselected_bg).border_color(unselected_border)
            }
        })
        .into_any_element()
}

fn secondary_for_disk(entry: &DiskEntry) -> Option<String> {
    let trimmed = entry.name.trim();
    if trimmed.is_empty() || trimmed == entry.mount_point {
        return None;
    }
    Some(trimmed.to_string())
}

impl Render for DiskPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(anchor) = self.anchor else {
            return div().into_any_element();
        };
        let Some(disk) = self.disk.clone() else {
            return div().into_any_element();
        };

        let open = self.open;
        let entity = cx.entity().downgrade();
        let multi_disk = disk.disks.len() > 1;
        let selected_mount = self
            .selected_mounts
            .get(&self.tab_id)
            .and_then(|m| m.as_deref())
            .filter(|mp| disk.find_mount(mp).is_some())
            .map(str::to_string);

        // Compute natural popover height capped to viewport & MAX_PANEL_H.
        let viewport = window.viewport_size();
        let margin = 10.0_f32;
        let win_w = f32::from(viewport.width);
        let win_h = f32::from(viewport.height);

        let disk_count = disk.disks.len().max(1);
        let natural_h = if multi_disk {
            HEADER_H + LIST_PAD_Y + ROW_H + DIVIDER_H + (disk_count as f32) * ROW_H
        } else {
            HEADER_H + LIST_PAD_Y + ROW_H
        };
        let panel_h = natural_h
            .min(MAX_PANEL_H)
            .min((win_h - 64.0).max(HEADER_H + ROW_H + LIST_PAD_Y));

        // Center horizontally above the clicked disk chip, clamped inside window.
        let x = (f32::from(anchor.x) - PANEL_W * 0.5)
            .clamp(margin, (win_w - PANEL_W - margin).max(margin));
        let mut y = f32::from(anchor.y) - panel_h - 14.0;
        if y < margin {
            y = (f32::from(anchor.y) + 18.0).clamp(margin, (win_h - panel_h - margin).max(margin));
        }

        let pop_config = PopConfig::new(size(px(PANEL_W), px(panel_h)))
            .target(PopTarget::Point(point(px(x), px(y))))
            .viewport_margin(px(margin))
            .initial_scale_xy(0.42, 0.32)
            .spring(SPRING_POPOVER);

        let overlay_id = ElementId::Name("toolbar-disk-popover-overlay".into());
        let panel_id = ElementId::Name(POPOVER_ID.into());
        let scroll_handle = self.scroll_handle.clone();

        // Build list rows.
        let mut list = div()
            .id("toolbar-disk-popover-list")
            .w_full()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&scroll_handle)
            .px_1p5()
            .py_1()
            .flex()
            .flex_col();

        if multi_disk {
            let e_all = entity.clone();
            list = list
                .child(render_disk_row(
                    ElementId::Name("disk-row-all".into()),
                    t!("toolbar.disk_all").to_string(),
                    Some(t!("toolbar.disk_total_hint").to_string()),
                    disk.used,
                    disk.total,
                    selected_mount.is_none(),
                    true,
                    Some(move |_e: &ClickEvent, _w: &mut Window, cx: &mut App| {
                        let _ = e_all.update(cx, |this, cx| this.select_mount(None, cx));
                    }),
                ))
                .child(
                    div()
                        .w_full()
                        .h_px()
                        .my_1()
                        .bg(rgb(border())),
                );
        }

        for (idx, entry) in disk.disks.iter().enumerate() {
            let is_sel = selected_mount.as_deref() == Some(entry.mount_point.as_str());
            let mount_for_click = entry.mount_point.clone();
            let e_row = entity.clone();
            list = list.child(render_disk_row(
                ElementId::Name(format!("disk-row-{idx}").into()),
                entry.mount_point.clone(),
                secondary_for_disk(entry),
                entry.used,
                entry.total,
                is_sel,
                multi_disk,
                multi_disk.then(move || {
                    let mount = mount_for_click.clone();
                    let entity = e_row.clone();
                    move |_e: &ClickEvent, _w: &mut Window, cx: &mut App| {
                        let _ = entity.update(cx, |this, cx| {
                            this.select_mount(Some(mount.clone()), cx);
                        });
                    }
                }),
            ));
        }

        div()
            .id(overlay_id.clone())
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .when(open, {
                let entity = entity.clone();
                move |el| {
                    el.occlude().on_click(move |_e, _w, cx| {
                        let _ = entity.update(cx, |this, cx| this.hide(cx));
                    })
                }
            })
            .with_transition(overlay_id)
            .transition_when_else(
                open,
                duration_base(),
                EASE_STANDARD,
                |el| el.bg(rgba(0x00000000)),
                |el| el.bg(rgba(0x00000000)),
            )
            .child(
                div()
                    .id(panel_id.clone())
                    .h(px(panel_h))
                    .flex()
                    .flex_col()
                    .bg(rgb(command_bg()))
                    .border_1()
                    .border_color(rgb(command_border()))
                    .rounded(RADIUS_LG)
                    .shadow_lg()
                    .overflow_hidden()
                    .with_pop_origin(panel_id, open, window, pop_config)
                    .when(open, |el| {
                        el.on_click(|_e, _w, cx| {
                            cx.stop_propagation();
                        })
                    })
                    // Compact header
                    .child(
                        div()
                            .h(px(HEADER_H))
                            .flex_shrink_0()
                            .px_3()
                            .border_b_1()
                            .border_color(rgb(border()))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        svg()
                                            .path("icons/hard-drive.svg")
                                            .size(px(13.0))
                                            .text_color(rgb(text_muted())),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(text_primary()))
                                            .child(t!("toolbar.disk_usage").to_string()),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(mono_font())
                                    .text_size(px(11.0))
                                    .text_color(rgb(text_muted()))
                                    .child(format_ratio(disk.used, disk.total)),
                            ),
                    )
                    // Scrollable volume list
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(list)
                            .child(ScrollbarOverlay::vertical(
                                "toolbar-disk-popover-scrollbar",
                                scroll_handle,
                            )),
                    ),
            )
            .into_any_element()
    }
}
