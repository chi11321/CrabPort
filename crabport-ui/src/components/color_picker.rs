//! Interactive RGBA Color Picker component.
//!
//! Provides:
//! - [`render_color_swatch`]: a reusable checkerboard-backed swatch box that
//!   accurately previews translucent RGBA colors.
//! - [`render_color_swatch_trigger`]: a compact clickable color-chip trigger
//!   (`42 × 24 px`) with inset frame and hover/active border feedback.
//! - [`ColorPickerPopover`]: a floating, origin-anchored spring popover
//!   (`gpui_animation::preset::pop`) with a 2D Saturation/Value pad, Hue
//!   spectrum slider, Alpha (opacity) slider with checkerboard backing,
//!   inline editable HEX / RGBA text input, `HEX` ↔ `RGBA` format switch,
//!   quick opacity stops (`100% / 75% / 50% / 0%`), and curated preset
//!   swatches.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::preset::pop::{PopConfig, PopTarget, PopTransitionExt, record_pop_origin};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Sizable, Size as ComponentSize};
use rust_i18n::t;

use crate::color::*;
use crate::components::list_row::mono_font;
use crate::motion::{
    EASE_LINEAR, EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, SPRING_POPOVER, duration_base,
    duration_fast, speed_multiplier,
};

const POPOVER_ID: &str = "color-picker-popover";
const POPOVER_W: f32 = 264.0;
const POPOVER_H: f32 = 336.0;
const SV_HEIGHT: f32 = 132.0;
const SLIDER_HEIGHT: f32 = 12.0;
const DISMISS_MS: u64 = 240;

const PRESET_SWATCHES: &[&str] = &[
    "#111216", "#181a22", "#262936", "#6e7ae2", "#38bdf8", "#34d399", "#fbbf24", "#f87171",
];

const QUICK_ALPHAS: &[(u8, &str)] = &[(255, "100%"), (191, "75%"), (128, "50%"), (0, "0%")];

/// Output string format emitted by [`ColorPickerPopover`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorFormat {
    /// `#rrggbb` when opaque (`a == 255`), `#rrggbbaa` when translucent.
    Hex,
    /// CSS `rgba(r, g, b, a)` with 0..1 alpha.
    Rgba,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PickerDrag {
    Sv,
    Hue,
    Alpha,
}

/// Paint a crisp alternating transparency checkerboard across `bounds`.
fn render_checkerboard(cell_px: f32) -> impl IntoElement {
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            let light = rgb(0x3a3e4c);
            let dark = rgb(0x22252f);
            let cols = (w / cell_px).ceil() as usize;
            let rows = (h / cell_px).ceil() as usize;
            for r in 0..rows {
                let y = oy + r as f32 * cell_px;
                let ch = (oy + h - y).min(cell_px);
                for c in 0..cols {
                    let x = ox + c as f32 * cell_px;
                    let cw = (ox + w - x).min(cell_px);
                    let color = if (r + c) % 2 == 0 { light } else { dark };
                    window.paint_quad(fill(
                        Bounds::new(Point::new(px(x), px(y)), Size::new(px(cw), px(ch))),
                        color,
                    ));
                }
            }
        },
    )
    .size_full()
}

/// Reusable checkerboard-backed color swatch (`size_px × size_px`) that shows
/// full RGBA transparency cleanly against a crisp checker background.
pub fn render_color_swatch(value: &str, size_px: f32) -> Div {
    let parsed = parse_color_rgba(value);
    div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(4.0))
        .overflow_hidden()
        .border_1()
        .border_color(rgb(border()))
        .flex_shrink_0()
        .child(render_checkerboard((size_px * 0.35).clamp(3.0, 6.0)))
        .when_some(parsed, |el, col| {
            el.child(div().absolute().inset_0().bg(col))
        })
}

/// Clickable inset-framed color-chip trigger (`42 × 24 px`) meant to sit on a
/// settings/editor row as the sole external indicator for a color field.
///
/// Clicking fires `on_open` with the window-relative click coordinate so the
/// caller can launch [`ColorPickerPopover::open`] directly from the swatch.
pub fn render_color_swatch_trigger(
    id: impl Into<ElementId>,
    value: &str,
    active: bool,
    on_open: impl Fn(Point<Pixels>, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let el_id = id.into();
    let parsed = parse_color_rgba(value);
    let rest_border = if active {
        input_border_focused()
    } else {
        border()
    };
    let hover_border = if active {
        input_border_focused()
    } else {
        input_border_hover()
    };

    div()
        .id(el_id.clone())
        .w(px(42.0))
        .h(px(24.0))
        .p(px(2.0))
        .rounded(RADIUS_SM)
        .bg(rgb(input_bg()))
        .border_1()
        .border_color(rgb(rest_border))
        .cursor_pointer()
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
            on_open(event.position, window, cx);
            cx.stop_propagation();
        })
        .with_transition(el_id)
        .transition_on_hover(duration_fast(), EASE_LINEAR, move |hovered, el| {
            el.border_color(rgb(if *hovered { hover_border } else { rest_border }))
        })
        .child(
            div()
                .relative()
                .size_full()
                .rounded(px(3.5))
                .overflow_hidden()
                .child(render_checkerboard(5.0))
                .when_some(parsed, |el, col| {
                    el.child(div().absolute().inset_0().bg(col))
                }),
        )
        .into_any_element()
}

/// Floating interactive RGBA color picker popover backed by
/// `gpui_animation::preset::pop` spring motion.
pub struct ColorPickerPopover {
    open: bool,
    anchor: Option<Point<Pixels>>,
    generation: u64,
    hue: f32,
    sat: f32,
    val: f32,
    alpha: f32,
    format: ColorFormat,
    drag: Option<PickerDrag>,
    sv_bounds: Rc<Cell<Bounds<Pixels>>>,
    hue_bounds: Rc<Cell<Bounds<Pixels>>>,
    alpha_bounds: Rc<Cell<Bounds<Pixels>>>,
    input: Option<Entity<InputState>>,
    input_focused: bool,
    input_invalid: bool,
    /// Last value pushed programmatically into `input` via `set_value`.
    /// Prevents the resulting `InputEvent::Change` from feeding back into
    /// slider state or double-emitting `on_change`.
    last_synced_text: Option<String>,
    on_change: Option<Rc<dyn Fn(String, &mut App) + 'static>>,
}

impl ColorPickerPopover {
    pub fn new() -> Self {
        Self {
            open: false,
            anchor: None,
            generation: 0,
            hue: 230.0,
            sat: 0.5,
            val: 0.9,
            alpha: 1.0,
            format: ColorFormat::Hex,
            drag: None,
            sv_bounds: Rc::new(Cell::new(Bounds::default())),
            hue_bounds: Rc::new(Cell::new(Bounds::default())),
            alpha_bounds: Rc::new(Cell::new(Bounds::default())),
            input: None,
            input_focused: false,
            input_invalid: false,
            last_synced_text: None,
            on_change: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// True while the popover is visible or playing its spring shrink-out.
    pub fn is_mounted(&self) -> bool {
        self.anchor.is_some()
    }

    fn ensure_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(ref input) = self.input {
            return input.clone();
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t!("window.theme_editor.color_placeholder").to_string())
        });
        cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Focus => {
                this.input_focused = true;
                cx.notify();
            }
            InputEvent::Blur => {
                this.input_focused = false;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if !this.input_invalid {
                    this.close(cx);
                }
            }
            InputEvent::Change { .. } => {
                if !this.open {
                    return;
                }
                let raw = input.read(cx).value().to_string();
                if this.last_synced_text.as_deref() == Some(raw.as_str()) {
                    return;
                }
                this.last_synced_text = None;
                this.handle_text_edit(raw, cx);
            }
        })
        .detach();
        self.input = Some(input.clone());
        input
    }

    fn sync_input_text(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self.input.clone() {
            self.last_synced_text = Some(text.clone());
            input.update(cx, |state, cx| {
                state.set_value(text, window, cx);
            });
            self.input_invalid = false;
        }
    }

    fn handle_text_edit(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.input_invalid = false;
            if let Some(cb) = self.on_change.clone() {
                cb(String::new(), cx);
            }
            cx.notify();
            return;
        }
        if let Some((r, g, b, a)) = parse_color_parts(trimmed) {
            self.format = if trimmed.to_ascii_lowercase().starts_with("rgb") {
                ColorFormat::Rgba
            } else {
                ColorFormat::Hex
            };
            let (h, s, v, af) = rgba_to_hsva(r, g, b, a);
            // Keep current hue when saturation is ~0 (achromatic grays/black/white)
            // so the hue slider doesn't jump to 0° while editing grayscale colors.
            if s > 0.005 {
                self.hue = h;
            }
            self.sat = s;
            self.val = v;
            self.alpha = af;
            self.input_invalid = false;
            if let Some(cb) = self.on_change.clone() {
                cb(trimmed.to_string(), cx);
            }
        } else {
            self.input_invalid = true;
        }
        cx.notify();
    }

    /// Open the picker emerging from `anchor`, seeded from `initial` color
    /// text (accepts `#rrggbb`, `#rrggbbaa`, `rgb(...)`, `rgba(...)`, or empty).
    pub fn open(
        &mut self,
        initial: &str,
        anchor: Point<Pixels>,
        window: &mut Window,
        on_change: impl Fn(String, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let trimmed = initial.trim();
        self.format = if trimmed.to_ascii_lowercase().starts_with("rgb") {
            ColorFormat::Rgba
        } else {
            ColorFormat::Hex
        };
        let (r, g, b, a) = parse_color_parts(trimmed).unwrap_or((110, 122, 226, 255));
        let (h, s, v, af) = rgba_to_hsva(r, g, b, a);
        self.hue = h;
        self.sat = s;
        self.val = v;
        self.alpha = af;
        self.anchor = Some(anchor);
        self.drag = None;
        self.on_change = Some(Rc::new(on_change));
        self.open = true;

        let _ = self.ensure_input(window, cx);
        let invalid = !trimmed.is_empty() && parse_color_parts(trimmed).is_none();
        self.sync_input_text(trimmed.to_string(), window, cx);
        self.input_invalid = invalid;

        record_pop_origin(POPOVER_ID, anchor);
        cx.notify();
    }

    /// Begin the spring shrink-out dismiss animation.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let dismiss_gen = self.generation;
        self.open = false;
        self.drag = None;
        self.input_focused = false;
        cx.notify();

        let dismiss_ms = ((DISMISS_MS as f32) * speed_multiplier())
            .round()
            .max(40.0) as u64;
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

    pub fn current_rgba(&self) -> (u8, u8, u8, u8) {
        hsva_to_rgba(self.hue, self.sat, self.val, self.alpha)
    }

    pub fn formatted_value(&self) -> String {
        let (r, g, b, a) = self.current_rgba();
        match self.format {
            ColorFormat::Hex => format_hex_rgba(r, g, b, a),
            ColorFormat::Rgba => format_css_rgba(r, g, b, a),
        }
    }

    fn emit_from_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let formatted = self.formatted_value();
        self.sync_input_text(formatted.clone(), window, cx);
        if let Some(cb) = self.on_change.clone() {
            cb(formatted, cx);
        }
    }

    fn apply_drag_position(
        &mut self,
        target: PickerDrag,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            PickerDrag::Sv => {
                let b = self.sv_bounds.get();
                let w = f32::from(b.size.width).max(1.0);
                let h = f32::from(b.size.height).max(1.0);
                let nx = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
                let ny = ((f32::from(pos.y) - f32::from(b.origin.y)) / h).clamp(0.0, 1.0);
                self.sat = nx;
                self.val = 1.0 - ny;
            }
            PickerDrag::Hue => {
                let b = self.hue_bounds.get();
                let w = f32::from(b.size.width).max(1.0);
                let nx = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
                // Keep strictly below 360.0 so hue wraps cleanly without snapping back to 0.
                self.hue = (nx * 359.9).clamp(0.0, 359.9);
            }
            PickerDrag::Alpha => {
                let b = self.alpha_bounds.get();
                let w = f32::from(b.size.width).max(1.0);
                let nx = ((f32::from(pos.x) - f32::from(b.origin.x)) / w).clamp(0.0, 1.0);
                self.alpha = nx;
            }
        }
        self.emit_from_controls(window, cx);
        cx.notify();
    }

    fn compute_position(anchor: Point<Pixels>, viewport: Size<Pixels>) -> Point<Pixels> {
        let vw = f32::from(viewport.width);
        let vh = f32::from(viewport.height);
        let margin = 12.0;
        let ax = f32::from(anchor.x);
        let ay = f32::from(anchor.y);

        // Open neatly aligned below-left of the right-anchored swatch, flipping
        // above when close to the bottom edge.
        let mut x = ax - POPOVER_W + 24.0;
        let mut y = ay + 18.0;
        if x + POPOVER_W + margin > vw {
            x = (vw - POPOVER_W - margin).max(margin);
        }
        if x < margin {
            x = margin;
        }
        if y + POPOVER_H + margin > vh {
            y = (ay - POPOVER_H - 14.0).max(margin);
        }
        if y < margin {
            y = margin;
        }
        Point::new(px(x), px(y))
    }
}

impl Default for ColorPickerPopover {
    fn default() -> Self {
        Self::new()
    }
}

impl Render for ColorPickerPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(anchor) = self.anchor else {
            return div().absolute().size_0().into_any_element();
        };

        let open = self.open;
        let input_state = self.ensure_input(window, cx);
        let pos = Self::compute_position(anchor, window.viewport_size());

        let pop_config = PopConfig::new(size(px(POPOVER_W), px(POPOVER_H)))
            .target(PopTarget::Point(pos))
            .viewport_margin(px(12.0))
            .initial_scale_xy(0.42, 0.32)
            .spring(SPRING_POPOVER);

        let (r, g, b, a) = self.current_rgba();
        let current_col = parts_to_rgba(r, g, b, a);
        let current_opaque = parts_to_rgba(r, g, b, 255);
        let (hr, hg, hb, _) = hsva_to_rgba(self.hue, 1.0, 1.0, 1.0);
        let pure_hue = parts_to_rgba(hr, hg, hb, 255);
        let alpha_pct = ((a as f32 / 255.0) * 100.0).round() as u32;
        let formatted = self.formatted_value();
        let format = self.format;
        let input_focused = self.input_focused;
        let input_invalid = self.input_invalid;

        let sv_bounds_cell = self.sv_bounds.clone();
        let hue_bounds_cell = self.hue_bounds.clone();
        let alpha_bounds_cell = self.alpha_bounds.clone();
        let entity = cx.entity().clone();
        let entity_for_drag = entity.clone();
        let entity_for_close = entity.clone();
        let entity_for_sv = entity.clone();
        let entity_for_hue = entity.clone();
        let entity_for_alpha = entity.clone();
        let entity_for_fmt_hex = entity.clone();
        let entity_for_fmt_rgba = entity.clone();

        // Hue rainbow segments (6 equal stops across 0..360°).
        let hue_stops: &[(u32, u32)] = &[
            (0xFF0000_FF, 0xFFFF00_FF),
            (0xFFFF00_FF, 0x00FF00_FF),
            (0x00FF00_FF, 0x00FFFF_FF),
            (0x00FFFF_FF, 0x0000FF_FF),
            (0x0000FF_FF, 0xFF00FF_FF),
            (0xFF00FF_FF, 0xFF0000_FF),
        ];

        let alpha_start = parts_to_rgba(r, g, b, 0);
        let alpha_end = parts_to_rgba(r, g, b, 255);

        let sat = self.sat;
        let val = self.val;
        let hue_frac = (self.hue / 360.0).clamp(0.0, 1.0);
        let alpha_frac = self.alpha.clamp(0.0, 1.0);

        let overlay_id = ElementId::Name("color-picker-overlay".into());
        let panel_id = ElementId::Name(POPOVER_ID.into());
        let input_shell_id = ElementId::Name("color-picker-input-shell".into());

        let input_bg_col = if input_focused {
            input_bg_focused()
        } else {
            input_bg()
        };
        let input_border_col = if input_invalid {
            input_border_error()
        } else if input_focused {
            input_border_focused()
        } else {
            input_border()
        };

        div()
            .id(overlay_id.clone())
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .when(open, |el| {
                el.occlude()
                    .on_mouse_down(MouseButton::Left, move |_e, _w, cx| {
                        entity_for_close.update(cx, |this, cx| this.close(cx));
                    })
            })
            .with_transition(overlay_id)
            .transition_when_else(
                open,
                duration_base(),
                EASE_STANDARD,
                |el| el.bg(rgba(0x00000000)),
                |el| el.bg(rgba(0x00000000)),
            )
            // Window-level drag listener for smooth SV / Hue / Alpha scrubbing.
            .child(
                canvas(
                    |_bounds, _window, _cx| {},
                    move |_bounds, _state, window, _cx| {
                        let e_move = entity_for_drag.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let _ = e_move.update(cx, |this, cx| {
                                if let Some(drag) = this.drag {
                                    this.apply_drag_position(drag, event.position, window, cx);
                                }
                            });
                        });
                        let e_up = entity_for_drag.clone();
                        window.on_mouse_event(move |_event: &MouseUpEvent, phase, _window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let _ = e_up.update(cx, |this, cx| {
                                if this.drag.take().is_some() {
                                    cx.notify();
                                }
                            });
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
            // Origin-anchored spring popover card
            .child(
                div()
                    .id(panel_id.clone())
                    .h(px(POPOVER_H))
                    .p_3()
                    .rounded(RADIUS_LG)
                    .bg(command_bg_rgba())
                    .border_1()
                    .border_color(command_border_rgba())
                    .shadow_lg()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .when(open, |el| {
                        el.on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                            cx.stop_propagation();
                        })
                    })
                    .with_pop_origin(panel_id, open, window, pop_config)
                    // ---- 1. 2D Saturation / Value gradient pad ----
                    .child(
                        div()
                            .id("color-picker-sv")
                            .relative()
                            .w_full()
                            .h(px(SV_HEIGHT))
                            .flex_shrink_0()
                            .rounded(RADIUS_SM)
                            .overflow_hidden()
                            .border_1()
                            .border_color(rgba((border() << 8) | 0xCC))
                            .bg(pure_hue)
                            .cursor_crosshair()
                            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                entity_for_sv.update(cx, |this, cx| {
                                    this.drag = Some(PickerDrag::Sv);
                                    this.apply_drag_position(
                                        PickerDrag::Sv,
                                        event.position,
                                        window,
                                        cx,
                                    );
                                });
                                cx.stop_propagation();
                            })
                            // White -> transparent (left to right)
                            .child(div().absolute().inset_0().bg(linear_gradient(
                                90.0,
                                linear_color_stop(rgba(0xFFFFFF_FF), 0.0),
                                linear_color_stop(rgba(0xFFFFFF_00), 1.0),
                            )))
                            // Transparent -> black (top to bottom)
                            .child(div().absolute().inset_0().bg(linear_gradient(
                                180.0,
                                linear_color_stop(rgba(0x000000_00), 0.0),
                                linear_color_stop(rgba(0x000000_FF), 1.0),
                            )))
                            // Bounds recorder canvas
                            .child(
                                canvas(
                                    move |bounds, _window, _cx| {
                                        sv_bounds_cell.set(bounds);
                                    },
                                    |_bounds, _state, _window, _cx| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            // Crosshair thumb
                            .child(
                                div()
                                    .absolute()
                                    .left(relative(sat))
                                    .top(relative(1.0 - val))
                                    .ml(px(-6.0))
                                    .mt(px(-6.0))
                                    .size(px(12.0))
                                    .rounded_full()
                                    .bg(current_opaque)
                                    .border_2()
                                    .border_color(rgb(0xFFFFFF))
                                    .shadow_md(),
                            ),
                    )
                    // ---- 2. Hue spectrum bar ----
                    .child(
                        div()
                            .id("color-picker-hue")
                            .relative()
                            .w_full()
                            .h(px(SLIDER_HEIGHT))
                            .flex_shrink_0()
                            .rounded_full()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                entity_for_hue.update(cx, |this, cx| {
                                    this.drag = Some(PickerDrag::Hue);
                                    this.apply_drag_position(
                                        PickerDrag::Hue,
                                        event.position,
                                        window,
                                        cx,
                                    );
                                });
                                cx.stop_propagation();
                            })
                            .child(
                                div()
                                    .size_full()
                                    .rounded_full()
                                    .overflow_hidden()
                                    .flex()
                                    .flex_row()
                                    .children(hue_stops.iter().map(|&(c0, c1)| {
                                        div().flex_1().h_full().bg(linear_gradient(
                                            90.0,
                                            linear_color_stop(rgba(c0), 0.0),
                                            linear_color_stop(rgba(c1), 1.0),
                                        ))
                                    })),
                            )
                            .child(
                                canvas(
                                    move |bounds, _window, _cx| {
                                        hue_bounds_cell.set(bounds);
                                    },
                                    |_bounds, _state, _window, _cx| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .left(relative(hue_frac))
                                    .top(px(-1.0))
                                    .ml(px(-7.0))
                                    .size(px(14.0))
                                    .rounded_full()
                                    .bg(pure_hue)
                                    .border_2()
                                    .border_color(rgb(0xFFFFFF))
                                    .shadow_sm(),
                            ),
                    )
                    // ---- 3. Alpha (opacity) slider with checkerboard ----
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .flex_shrink_0()
                            .child(
                                div()
                                    .id("color-picker-alpha")
                                    .relative()
                                    .flex_1()
                                    .h(px(SLIDER_HEIGHT))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                        entity_for_alpha.update(cx, |this, cx| {
                                            this.drag = Some(PickerDrag::Alpha);
                                            this.apply_drag_position(
                                                PickerDrag::Alpha,
                                                event.position,
                                                window,
                                                cx,
                                            );
                                        });
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .size_full()
                                            .rounded_full()
                                            .overflow_hidden()
                                            .relative()
                                            .child(render_checkerboard(4.0))
                                            .child(div().absolute().inset_0().bg(linear_gradient(
                                                90.0,
                                                linear_color_stop(alpha_start, 0.0),
                                                linear_color_stop(alpha_end, 1.0),
                                            ))),
                                    )
                                    .child(
                                        canvas(
                                            move |bounds, _window, _cx| {
                                                alpha_bounds_cell.set(bounds);
                                            },
                                            |_bounds, _state, _window, _cx| {},
                                        )
                                        .absolute()
                                        .inset_0(),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(relative(alpha_frac))
                                            .top(px(-1.0))
                                            .ml(px(-7.0))
                                            .size(px(14.0))
                                            .rounded_full()
                                            .bg(current_col)
                                            .border_2()
                                            .border_color(rgb(0xFFFFFF))
                                            .shadow_sm(),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(34.0))
                                    .text_right()
                                    .font_family(mono_font())
                                    .text_size(px(10.5))
                                    .text_color(rgb(text_muted()))
                                    .child(format!("{alpha_pct}%")),
                            ),
                    )
                    // ---- 4. Live editable HEX / RGBA text input with preview swatch ----
                    .child(
                        div()
                            .id(input_shell_id.clone())
                            .w_full()
                            .h(px(28.0))
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .rounded(RADIUS_MD)
                            .bg(rgb(input_bg_col))
                            .border_1()
                            .border_color(rgb(input_border_col))
                            .overflow_hidden()
                            .with_transition(input_shell_id)
                            .transition_on_hover(duration_fast(), EASE_LINEAR, move |hovered, el| {
                                if input_invalid || input_focused {
                                    el
                                } else if *hovered {
                                    el.border_color(rgb(input_border_hover()))
                                } else {
                                    el.border_color(rgb(input_border()))
                                }
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .pl(px(6.0))
                                    .pr(px(4.0))
                                    .flex_shrink_0()
                                    .child(render_color_swatch(&formatted, 16.0)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .font_family(mono_font())
                                    .child(
                                        Input::new(&input_state)
                                            .appearance(false)
                                            .bordered(false)
                                            .with_size(ComponentSize::XSmall),
                                    ),
                            ),
                    )
                    // ---- 5. RGB readout (or invalid hint) + HEX/RGBA format toggle ----
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .flex_shrink_0()
                            .child(if input_invalid {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(10.0))
                                    .text_color(rgb(input_border_error()))
                                    .child(t!("window.theme_editor.invalid_color").to_string())
                            } else {
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(mono_font())
                                    .text_size(px(10.0))
                                    .text_color(rgb(text_muted()))
                                    .child(format!("R {r}  G {g}  B {b}"))
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .p_0p5()
                                    .rounded(RADIUS_SM)
                                    .bg(rgb(bg_base()))
                                    .border_1()
                                    .border_color(rgb(border()))
                                    .child(format_pill(
                                        "cp-fmt-hex",
                                        "HEX",
                                        format == ColorFormat::Hex,
                                        move |w, cx| {
                                            entity_for_fmt_hex.update(cx, |this, cx| {
                                                this.format = ColorFormat::Hex;
                                                this.emit_from_controls(w, cx);
                                                cx.notify();
                                            });
                                        },
                                    ))
                                    .child(format_pill(
                                        "cp-fmt-rgba",
                                        "RGBA",
                                        format == ColorFormat::Rgba,
                                        move |w, cx| {
                                            entity_for_fmt_rgba.update(cx, |this, cx| {
                                                this.format = ColorFormat::Rgba;
                                                this.emit_from_controls(w, cx);
                                                cx.notify();
                                            });
                                        },
                                    )),
                            ),
                    )
                    // ---- 6. Quick alpha stops ----
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .flex_shrink_0()
                            .children(QUICK_ALPHAS.iter().map(|&(alpha_byte, label)| {
                                let is_cur = (a as i16 - alpha_byte as i16).abs() <= 2;
                                let ent = entity.clone();
                                div()
                                    .id(ElementId::Name(format!("cp-alpha-{alpha_byte}").into()))
                                    .flex_1()
                                    .h(px(20.0))
                                    .rounded(RADIUS_SM)
                                    .bg(rgb(if is_cur {
                                        surface_active()
                                    } else {
                                        bg_base()
                                    }))
                                    .border_1()
                                    .border_color(rgb(if is_cur {
                                        input_border_focused()
                                    } else {
                                        border()
                                    }))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .font_family(mono_font())
                                    .text_size(px(9.5))
                                    .text_color(rgb(if is_cur {
                                        text_primary()
                                    } else {
                                        text_muted()
                                    }))
                                    .on_mouse_down(MouseButton::Left, move |_e, w, cx| {
                                        ent.update(cx, |this, cx| {
                                            this.alpha = alpha_byte as f32 / 255.0;
                                            this.emit_from_controls(w, cx);
                                            cx.notify();
                                        });
                                        cx.stop_propagation();
                                    })
                                    .child(label)
                            })),
                    )
                    // ---- 7. Curated preset swatches ----
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .flex_shrink_0()
                            .children(PRESET_SWATCHES.iter().enumerate().map(|(idx, hex)| {
                                let ent = entity.clone();
                                let hex_str = *hex;
                                div()
                                    .id(ElementId::Name(format!("cp-preset-{idx}").into()))
                                    .cursor_pointer()
                                    .rounded(RADIUS_MD)
                                    .on_mouse_down(MouseButton::Left, move |_e, w, cx| {
                                        if let Some((pr, pg, pb, _)) = parse_color_parts(hex_str) {
                                            let (ph, ps, pv, _) = rgba_to_hsva(pr, pg, pb, 255);
                                            ent.update(cx, |this, cx| {
                                                this.hue = ph;
                                                this.sat = ps;
                                                this.val = pv;
                                                this.emit_from_controls(w, cx);
                                                cx.notify();
                                            });
                                        }
                                        cx.stop_propagation();
                                    })
                                    .child(render_color_swatch(hex_str, 22.0))
                            })),
                    ),
            )
            .into_any_element()
    }
}

fn format_pill(
    id: &'static str,
    label: &'static str,
    active: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px_1p5()
        .h(px(18.0))
        .rounded(px(3.0))
        .bg(if active {
            rgb(surface_active())
        } else {
            rgba(0x0000_0000)
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .font_family(mono_font())
        .text_size(px(9.5))
        .text_color(rgb(if active {
            text_primary()
        } else {
            text_muted()
        }))
        .on_mouse_down(MouseButton::Left, move |_e, w, cx| {
            on_click(w, cx);
            cx.stop_propagation();
        })
        .child(label)
}
