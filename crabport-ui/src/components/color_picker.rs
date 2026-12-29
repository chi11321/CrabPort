//! Interactive RGBA Color Picker component.
//!
//! Provides:
//! - [`render_color_swatch`]: a reusable checkerboard-backed swatch box that
//!   accurately previews translucent RGBA colors.
//! - [`render_color_swatch_trigger`]: a compact clickable color-chip trigger
//!   (`42 × 24 px`) with inset frame and hover/active border feedback.
//! - [`ColorPickerPopover`]: a floating, origin-anchored spring popover
//!   (`gpui_animation::preset::pop`) with a 2D Saturation/Value pad, Hue
//!   spectrum slider, Alpha (opacity) slider with checkerboard backing, a
//!   [`Tabs`] group switching between a single `HEX` input and three `R / G / B`
//!   inputs for `RGBA`, and curated preset swatches.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Sizable, Size as ComponentSize};

use crate::color::*;
use crate::components::list_row::mono_font;
use crate::components::tabs::{TabPane, Tabs};
use crate::motion::{
    EASE_LINEAR, EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, duration_base, duration_fast,
};

const POPOVER_ID: &str = "color-picker-popover";
const FORMAT_TABS_ID: &str = "color-picker-format-tabs";
const POPOVER_W: f32 = 264.0;
const POPOVER_H: f32 = 318.0;
const SV_HEIGHT: f32 = 132.0;
const SLIDER_HEIGHT: f32 = 12.0;
const INPUT_PANE_H: f32 = 28.0;

const PRESET_SWATCHES: &[&str] = &[
    "#111216", "#181a22", "#262936", "#6e7ae2", "#38bdf8", "#34d399", "#fbbf24", "#f87171",
];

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PickerInputField {
    Hex,
    R,
    G,
    B,
}

#[derive(Clone)]
struct PickerInputs {
    hex: Entity<InputState>,
    r: Entity<InputState>,
    g: Entity<InputState>,
    b: Entity<InputState>,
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

/// Floating interactive RGBA color picker with plain opacity fade-in/out.
pub struct ColorPickerPopover {
    open: bool,
    anchor: Option<Point<Pixels>>,
    hue: f32,
    sat: f32,
    val: f32,
    alpha: f32,
    format: ColorFormat,
    drag: Option<PickerDrag>,
    sv_bounds: Rc<Cell<Bounds<Pixels>>>,
    hue_bounds: Rc<Cell<Bounds<Pixels>>>,
    alpha_bounds: Rc<Cell<Bounds<Pixels>>>,
    inputs: Option<PickerInputs>,
    focused_input: Option<PickerInputField>,
    hex_invalid: bool,
    rgb_invalid: [bool; 3],
    /// Last programmatic values written via `set_value`. Prevents resulting
    /// `InputEvent::Change` callbacks from feeding back into slider state.
    last_synced_hex: Option<String>,
    last_synced_rgb: [Option<String>; 3],
    on_change: Option<Rc<dyn Fn(String, &mut App) + 'static>>,
}

impl ColorPickerPopover {
    pub fn new() -> Self {
        Self {
            open: false,
            anchor: None,
            hue: 230.0,
            sat: 0.5,
            val: 0.9,
            alpha: 1.0,
            format: ColorFormat::Hex,
            drag: None,
            sv_bounds: Rc::new(Cell::new(Bounds::default())),
            hue_bounds: Rc::new(Cell::new(Bounds::default())),
            alpha_bounds: Rc::new(Cell::new(Bounds::default())),
            inputs: None,
            focused_input: None,
            hex_invalid: false,
            rgb_invalid: [false; 3],
            last_synced_hex: None,
            last_synced_rgb: [None, None, None],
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

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> PickerInputs {
        if let Some(ref inputs) = self.inputs {
            return inputs.clone();
        }
        let hex = cx.new(|cx| InputState::new(window, cx).placeholder("#rrggbb"));
        let r = cx.new(|cx| InputState::new(window, cx).placeholder("0"));
        let g = cx.new(|cx| InputState::new(window, cx).placeholder("0"));
        let b = cx.new(|cx| InputState::new(window, cx).placeholder("0"));

        cx.subscribe(&hex, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Focus => {
                this.focused_input = Some(PickerInputField::Hex);
                cx.notify();
            }
            InputEvent::Blur => {
                if this.focused_input == Some(PickerInputField::Hex) {
                    this.focused_input = None;
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if !this.hex_invalid {
                    this.close(cx);
                }
            }
            InputEvent::Change { .. } => {
                if !this.open {
                    return;
                }
                let raw = input.read(cx).value().to_string();
                if this.last_synced_hex.as_deref() == Some(raw.as_str()) {
                    return;
                }
                this.last_synced_hex = None;
                this.handle_hex_edit(raw, cx);
            }
        })
        .detach();

        for (channel, field, entity) in [
            (0usize, PickerInputField::R, &r),
            (1usize, PickerInputField::G, &g),
            (2usize, PickerInputField::B, &b),
        ] {
            cx.subscribe(
                entity,
                move |this, input, event: &InputEvent, cx| match event {
                    InputEvent::Focus => {
                        this.focused_input = Some(field);
                        cx.notify();
                    }
                    InputEvent::Blur => {
                        if this.focused_input == Some(field) {
                            this.focused_input = None;
                        }
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        if !this.rgb_invalid.iter().any(|&v| v) {
                            this.close(cx);
                        }
                    }
                    InputEvent::Change { .. } => {
                        if !this.open {
                            return;
                        }
                        let raw = input.read(cx).value().to_string();
                        if this.last_synced_rgb[channel].as_deref() == Some(raw.as_str()) {
                            return;
                        }
                        this.last_synced_rgb[channel] = None;
                        this.handle_rgb_channel_edit(channel, raw, cx);
                    }
                },
            )
            .detach();
        }

        let inputs = PickerInputs { hex, r, g, b };
        self.inputs = Some(inputs.clone());
        inputs
    }

    fn sync_all_inputs(
        &mut self,
        hex_override: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.inputs.clone() else {
            return;
        };
        let (r, g, b, a) = self.current_rgba();
        let hex_text = hex_override.unwrap_or_else(|| format_hex_rgba(r, g, b, a));
        let r_text = r.to_string();
        let g_text = g.to_string();
        let b_text = b.to_string();

        self.last_synced_hex = Some(hex_text.clone());
        self.last_synced_rgb = [
            Some(r_text.clone()),
            Some(g_text.clone()),
            Some(b_text.clone()),
        ];

        inputs
            .hex
            .update(cx, |state, cx| state.set_value(hex_text, window, cx));
        inputs
            .r
            .update(cx, |state, cx| state.set_value(r_text, window, cx));
        inputs
            .g
            .update(cx, |state, cx| state.set_value(g_text, window, cx));
        inputs
            .b
            .update(cx, |state, cx| state.set_value(b_text, window, cx));

        self.hex_invalid = false;
        self.rgb_invalid = [false; 3];
    }

    fn handle_hex_edit(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.hex_invalid = false;
            if let Some(cb) = self.on_change.clone() {
                cb(String::new(), cx);
            }
            cx.notify();
            return;
        }
        if let Some((r, g, b, a)) = parse_color_parts(trimmed) {
            let (h, s, v, af) = rgba_to_hsva(r, g, b, a);
            // Keep current hue when saturation is ~0 (achromatic grays/black/white)
            // so the hue slider doesn't jump to 0° while editing grayscale colors.
            if s > 0.005 {
                self.hue = h;
            }
            self.sat = s;
            self.val = v;
            self.alpha = af;
            self.hex_invalid = false;
            if let Some(cb) = self.on_change.clone() {
                cb(trimmed.to_string(), cx);
            }
        } else {
            self.hex_invalid = true;
        }
        cx.notify();
    }

    fn handle_rgb_channel_edit(&mut self, channel: usize, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        match trimmed.parse::<u8>() {
            Ok(val) => {
                self.rgb_invalid[channel] = false;
                let (mut r, mut g, mut b, _) = self.current_rgba();
                match channel {
                    0 => r = val,
                    1 => g = val,
                    _ => b = val,
                }
                let a = (self.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
                let (h, s, v, _) = rgba_to_hsva(r, g, b, a);
                if s > 0.005 {
                    self.hue = h;
                }
                self.sat = s;
                self.val = v;
                if let Some(cb) = self.on_change.clone() {
                    cb(format_css_rgba(r, g, b, a), cx);
                }
            }
            Err(_) => {
                self.rgb_invalid[channel] = true;
            }
        }
        cx.notify();
    }

    /// Open the picker anchored near `anchor`, seeded from `initial` color
    /// text (accepts `#rrggbb`, `#rrggbbaa`, `rgb(...)`, `rgba(...)`, or empty).
    pub fn open(
        &mut self,
        initial: &str,
        anchor: Point<Pixels>,
        window: &mut Window,
        on_change: impl Fn(String, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) {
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

        let _ = self.ensure_inputs(window, cx);
        let hex_invalid = !trimmed.is_empty() && parse_color_parts(trimmed).is_none();
        let hex_initial = if self.format == ColorFormat::Hex {
            Some(trimmed.to_string())
        } else {
            None
        };
        self.sync_all_inputs(hex_initial, window, cx);
        self.hex_invalid = hex_invalid;

        Tabs::cleanup_animation(&ElementId::Name(FORMAT_TABS_ID.into()), 2);
        cx.notify();
    }

    /// Begin the fade-out dismiss animation.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.open = false;
        self.drag = None;
        self.focused_input = None;
        cx.notify();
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
        self.sync_all_inputs(None, window, cx);
        let formatted = self.formatted_value();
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

/// Compact monospace input shell used inside the HEX and RGBA tab panes.
fn render_picker_input_shell(
    id: &'static str,
    state: &Entity<InputState>,
    focused: bool,
    invalid: bool,
    prefix: impl IntoElement,
) -> impl IntoElement {
    let shell_id = ElementId::Name(id.into());
    let bg_col = if focused {
        input_bg_focused()
    } else {
        input_bg()
    };
    let border_col = if invalid {
        input_border_error()
    } else if focused {
        input_border_focused()
    } else {
        input_border()
    };

    div()
        .id(shell_id.clone())
        .flex_1()
        .min_w_0()
        .h(px(INPUT_PANE_H))
        .flex()
        .flex_row()
        .items_center()
        .rounded(RADIUS_MD)
        .bg(rgb(bg_col))
        .border_1()
        .border_color(rgb(border_col))
        .overflow_hidden()
        .with_transition(shell_id)
        .transition_on_hover(duration_fast(), EASE_LINEAR, move |hovered, el| {
            if invalid || focused {
                el
            } else if *hovered {
                el.border_color(rgb(input_border_hover()))
            } else {
                el.border_color(rgb(input_border()))
            }
        })
        .child(prefix)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .items_center()
                .font_family(mono_font())
                .child(
                    Input::new(state)
                        .appearance(false)
                        .bordered(false)
                        .with_size(ComponentSize::XSmall),
                ),
        )
}

impl Render for ColorPickerPopover {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let presence =
            Presence::new(POPOVER_ID, self.open, duration_base(), EASE_STANDARD).sample(window, cx);
        if !presence.is_mounted() {
            if self.anchor.take().is_some() {
                Tabs::cleanup_animation(&ElementId::Name(FORMAT_TABS_ID.into()), 2);
            }
            return div().absolute().size_0().into_any_element();
        }
        let Some(anchor) = self.anchor else {
            return div().absolute().size_0().into_any_element();
        };

        let open = self.open;
        let inputs = self.ensure_inputs(window, cx);
        let pos = Self::compute_position(anchor, window.viewport_size());

        let (r, g, b, a) = self.current_rgba();
        let current_col = parts_to_rgba(r, g, b, a);
        let current_opaque = parts_to_rgba(r, g, b, 255);
        let (hr, hg, hb, _) = hsva_to_rgba(self.hue, 1.0, 1.0, 1.0);
        let pure_hue = parts_to_rgba(hr, hg, hb, 255);
        let alpha_pct = ((a as f32 / 255.0) * 100.0).round() as u32;
        let hex_preview = format_hex_rgba(r, g, b, a);
        let active_tab = match self.format {
            ColorFormat::Hex => 0,
            ColorFormat::Rgba => 1,
        };

        let sv_bounds_cell = self.sv_bounds.clone();
        let hue_bounds_cell = self.hue_bounds.clone();
        let alpha_bounds_cell = self.alpha_bounds.clone();
        let entity = cx.entity().clone();
        let entity_for_drag = entity.clone();
        let entity_for_close = entity.clone();
        let entity_for_sv = entity.clone();
        let entity_for_hue = entity.clone();
        let entity_for_alpha = entity.clone();
        let entity_for_tabs = entity.clone();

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

        // HEX pane: single full-width hex input with live swatch preview prefix.
        let hex_pane = div().w_full().flex().flex_row().child(
            render_picker_input_shell(
                "color-picker-hex-shell",
                &inputs.hex,
                self.focused_input == Some(PickerInputField::Hex),
                self.hex_invalid,
                div()
                    .flex()
                    .items_center()
                    .pl(px(6.0))
                    .pr(px(4.0))
                    .flex_shrink_0()
                    .child(render_color_swatch(&hex_preview, 16.0)),
            ),
        );

        // RGBA pane: three compact R / G / B inputs (0..255); alpha is driven by
        // the dedicated opacity slider directly above.
        let rgb_label = |ch: &'static str| {
            div()
                .pl(px(6.0))
                .pr(px(1.0))
                .flex_shrink_0()
                .font_family(mono_font())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(text_muted()))
                .child(ch)
        };
        let rgba_pane = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(render_picker_input_shell(
                "color-picker-r-shell",
                &inputs.r,
                self.focused_input == Some(PickerInputField::R),
                self.rgb_invalid[0],
                rgb_label("R"),
            ))
            .child(render_picker_input_shell(
                "color-picker-g-shell",
                &inputs.g,
                self.focused_input == Some(PickerInputField::G),
                self.rgb_invalid[1],
                rgb_label("G"),
            ))
            .child(render_picker_input_shell(
                "color-picker-b-shell",
                &inputs.b,
                self.focused_input == Some(PickerInputField::B),
                self.rgb_invalid[2],
                rgb_label("B"),
            ));

        let format_tabs = Tabs::new(FORMAT_TABS_ID)
            .active(active_tab)
            .on_change(move |idx, window, cx| {
                entity_for_tabs.update(cx, |this, cx| {
                    let next = if idx == 0 {
                        ColorFormat::Hex
                    } else {
                        ColorFormat::Rgba
                    };
                    if this.format != next {
                        this.format = next;
                        this.emit_from_controls(window, cx);
                        cx.notify();
                    }
                });
            })
            .pane(
                TabPane::new(
                    div().font_family(mono_font()).text_xs().child("HEX"),
                    hex_pane,
                )
                .height(px(INPUT_PANE_H)),
            )
            .pane(
                TabPane::new(
                    div().font_family(mono_font()).text_xs().child("RGBA"),
                    rgba_pane,
                )
                .height(px(INPUT_PANE_H)),
            );

        div()
            .id(overlay_id)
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
            // Floating color picker card (plain opacity fade)
            .child(
                div()
                    .id(panel_id)
                    .absolute()
                    .left(pos.x)
                    .top(pos.y)
                    .w(px(POPOVER_W))
                    .h(px(POPOVER_H))
                    .p_3()
                    .rounded(RADIUS_LG)
                    .bg(command_bg_rgba())
                    .border_1()
                    .border_color(command_border_rgba())
                    .shadow_lg()
                    .opacity(presence.progress)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .when(open, |el| {
                        el.on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                            cx.stop_propagation();
                        })
                    })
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
                    // ---- 4. HEX / RGBA segmented Tabs with live inputs ----
                    .child(div().w_full().flex_shrink_0().child(format_tabs))
                    // ---- 5. Curated preset swatches ----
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
