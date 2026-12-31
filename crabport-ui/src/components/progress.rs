//! Modern, circle-free in-progress indicators shared across the AI Agent,
//! Blocks mode, and the SSH/SFTP connection overlay.
//!
//! All animated glyphs paint directly on a single GPU [`canvas`] (zero
//! per-frame flexbox layout churn) or blend lightweight inline spans, and
//! derive their palette from the active CrabPort theme so they stay crisp on
//! both dark and light themes at any DPI.

use std::f32::consts::TAU;
use std::time::Duration;

use gpui::*;

use crate::color::{border, term_green, term_red};

/// Cycle duration for the 3×3 neural matrix pulse used by running tools & blocks.
const MATRIX_CYCLE: Duration = Duration::from_millis(1400);
/// Cycle duration for the contemplative 4-point sparkle constellation used while
/// the AI model is thinking.
const THINKING_CYCLE: Duration = Duration::from_millis(2200);
/// Cycle duration for the sweeping text highlight ("Thinking", "Running…").
const SHIMMER_CYCLE: Duration = Duration::from_millis(1900);
/// Cycle duration for the connection overlay's 3-bar signal beacon.
const BEACON_CYCLE: Duration = Duration::from_millis(750);
/// Cycle duration for the connection overlay's comet shimmer rail & title sheen.
const CONNECTION_CYCLE: Duration = Duration::from_millis(1400);

/// Visual state for [`connection_shimmer_rail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RailState {
    Active,
    Success,
    Error,
}

// ---------------------------------------------------------------------------
// 1. 3×3 Neural Matrix Loader (AI Agent & Blocks)
// ---------------------------------------------------------------------------

/// Modern 3×3 dot-matrix progress indicator with a smooth orbital-diagonal
/// luminance and micro-scale wave. Driven automatically by GPUI's animation
/// loop and stops immediately when unmounted.
pub(crate) fn neural_matrix_loader(
    id: impl Into<ElementId>,
    size: f32,
    color: u32,
) -> AnyElement {
    div()
        .size(px(size))
        .flex_shrink_0()
        .with_animation(
            id.into(),
            Animation::new(MATRIX_CYCLE).repeat(),
            move |el, delta| el.child(neural_matrix_frame(size, color, delta)),
        )
        .into_any_element()
}

/// Paint one frame of the 3×3 neural matrix at normalized `phase` (`0.0..1.0`).
pub(crate) fn neural_matrix_frame(size: f32, color: u32, phase: f32) -> AnyElement {
    let base: Rgba = rgb(color);
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let side = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            if side <= 0.0 {
                return;
            }
            let gap = side * 0.14;
            let cell_slot = (side - gap * 2.0) / 3.0;
            let ox = f32::from(bounds.origin.x) + (f32::from(bounds.size.width) - side) * 0.5;
            let oy = f32::from(bounds.origin.y) + (f32::from(bounds.size.height) - side) * 0.5;

            for row in 0..3 {
                for col in 0..3 {
                    let intensity = matrix_cell_intensity(row, col, phase);
                    let alpha = 0.16 + 0.84 * intensity;
                    let scale = 0.74 + 0.28 * intensity;
                    let dim = cell_slot * scale;
                    let cx = ox + (col as f32) * (cell_slot + gap) + cell_slot * 0.5;
                    let cy = oy + (row as f32) * (cell_slot + gap) + cell_slot * 0.5;

                    // Soft luminous halo behind peak cells.
                    if intensity > 0.55 {
                        let halo_t = (intensity - 0.55) / 0.45;
                        let halo_dim = dim * 1.48;
                        let halo_color = with_alpha(base, halo_t * 0.24);
                        paint_rounded_quad(
                            window,
                            cx - halo_dim * 0.5,
                            cy - halo_dim * 0.5,
                            halo_dim,
                            halo_dim,
                            halo_dim * 0.42,
                            halo_color,
                        );
                    }

                    paint_rounded_quad(
                        window,
                        cx - dim * 0.5,
                        cy - dim * 0.5,
                        dim,
                        dim,
                        dim * 0.36,
                        with_alpha(base, alpha),
                    );
                }
            }
        },
    )
    .size(px(size))
    .flex_shrink_0()
    .into_any_element()
}

/// Normalized cell intensity (`0.0..=1.0`) for `(row, col)` at `phase` (`0.0..1.0`).
///
/// Outer cells respond smoothly to a rotating directional wavefront; the center
/// cell breathes at twice the orbital frequency so the lattice feels cohesive
/// and continuously alive without stepping or flickering.
fn matrix_cell_intensity(row: usize, col: usize, phase: f32) -> f32 {
    let p = phase.rem_euclid(1.0);
    let theta = p * TAU;
    if row == 1 && col == 1 {
        let breath = 0.5 + 0.5 * (theta * 2.0 - 0.8).sin();
        return (0.38 + 0.52 * breath).clamp(0.0, 1.0);
    }
    let nx = (col as f32) - 1.0;
    let ny = (row as f32) - 1.0;
    // Project onto rotating unit vector (normalized by sqrt(2) for corners).
    let proj = (nx * theta.cos() + ny * theta.sin()) / std::f32::consts::SQRT_2;
    let wave = ((proj + 1.0) * 0.5).clamp(0.0, 1.0);
    wave.powf(2.1)
}

// ---------------------------------------------------------------------------
// 1b. Breathing 4-Point Sparkle Constellation (AI Thinking)
// ---------------------------------------------------------------------------

/// Contemplative 4-point sparkle constellation for the AI "Thinking" state —
/// visually distinct from [`neural_matrix_loader`] (which represents active
/// tool/command execution).
///
/// A primary concave 4-point star gently breathes in scale, concavity, and a
/// subtle ±10° sway while two micro satellite glints twinkle in alternating
/// phases beside it. Painted directly as GPU vector paths.
pub(crate) fn thinking_sparkle_loader(
    id: impl Into<ElementId>,
    size: f32,
    color: u32,
) -> AnyElement {
    div()
        .size(px(size))
        .flex_shrink_0()
        .with_animation(
            id.into(),
            Animation::new(THINKING_CYCLE).repeat(),
            move |el, delta| el.child(thinking_sparkle_frame(size, color, delta)),
        )
        .into_any_element()
}

/// Paint one frame of the AI thinking sparkle constellation at `phase` (`0.0..1.0`).
pub(crate) fn thinking_sparkle_frame(size: f32, color: u32, phase: f32) -> AnyElement {
    let base: Rgba = rgb(color);
    let bright = blend_rgba(base, rgb(0xffffff), 0.35);

    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let side = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            if side <= 0.0 {
                return;
            }
            let ox = f32::from(bounds.origin.x) + (f32::from(bounds.size.width) - side) * 0.5;
            let oy = f32::from(bounds.origin.y) + (f32::from(bounds.size.height) - side) * 0.5;

            let p = phase.rem_euclid(1.0);
            let main_pulse = thinking_pulse(p, 0.0);
            let sat_a = thinking_pulse(p, 0.34);
            let sat_b = thinking_pulse(p, 0.68);

            // Primary star (slightly lower-left to balance the two satellite glints).
            let main_cx = ox + side * 0.43;
            let main_cy = oy + side * 0.55;
            let main_r = side * (0.31 + 0.08 * main_pulse);
            let main_pinch = 0.24 - 0.07 * main_pulse;
            let sway = (p * TAU).sin() * 0.17; // gentle ±10° sway

            // Soft ambient glow behind the primary star at peak breath.
            if main_pulse > 0.35 {
                let halo_t = (main_pulse - 0.35) / 0.65;
                paint_four_point_star(
                    window,
                    main_cx,
                    main_cy,
                    main_r * 1.32,
                    main_pinch * 1.25,
                    sway,
                    with_alpha(base, halo_t * 0.22),
                );
            }

            paint_four_point_star(
                window,
                main_cx,
                main_cy,
                main_r,
                main_pinch,
                sway,
                with_alpha(blend_rgba(base, bright, main_pulse * 0.5), 0.72 + 0.28 * main_pulse),
            );

            // Upper-right micro satellite sparkle.
            paint_four_point_star(
                window,
                ox + side * 0.79,
                oy + side * 0.24,
                side * (0.09 + 0.10 * sat_a),
                0.22,
                -sway * 0.6,
                with_alpha(blend_rgba(base, bright, sat_a * 0.6), 0.20 + 0.80 * sat_a),
            );

            // Lower-right micro satellite sparkle.
            paint_four_point_star(
                window,
                ox + side * 0.84,
                oy + side * 0.69,
                side * (0.06 + 0.08 * sat_b),
                0.24,
                sway * 0.5,
                with_alpha(blend_rgba(base, bright, sat_b * 0.6), 0.16 + 0.78 * sat_b),
            );
        },
    )
    .size(px(size))
    .flex_shrink_0()
    .into_any_element()
}

/// Smooth eased breathing pulse (`0.0..=1.0`) shifted by `offset` (`0.0..1.0`).
fn thinking_pulse(phase: f32, offset: f32) -> f32 {
    let angle = (phase - offset).rem_euclid(1.0) * TAU;
    let s = (0.5 - 0.5 * angle.cos()).clamp(0.0, 1.0);
    s.powf(1.6)
}

/// Paint a crisp anti-aliased concave 4-point star (`✦`) using quadratic
/// Bezier curves centered at `(cx, cy)`.
fn paint_four_point_star(
    window: &mut Window,
    cx: f32,
    cy: f32,
    radius: f32,
    pinch: f32,
    angle: f32,
    color: Rgba,
) {
    if radius <= 0.1 || color.a <= 0.005 {
        return;
    }
    let (sin_a, cos_a) = angle.sin_cos();
    let rot = |x: f32, y: f32| -> Point<Pixels> {
        Point::new(
            px(cx + x * cos_a - y * sin_a),
            px(cy + x * sin_a + y * cos_a),
        )
    };
    let c = radius * pinch;
    let top = rot(0.0, -radius);
    let right = rot(radius, 0.0);
    let bottom = rot(0.0, radius);
    let left = rot(-radius, 0.0);

    let mut builder = PathBuilder::fill();
    builder.move_to(top);
    builder.curve_to(right, rot(c, -c));
    builder.curve_to(bottom, rot(c, c));
    builder.curve_to(left, rot(-c, c));
    builder.curve_to(top, rot(-c, -c));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

// ---------------------------------------------------------------------------
// 2. Shimmering Status Text ("Thinking", "Running…", "Connecting…")
// ---------------------------------------------------------------------------

/// Renders a short status label with a smooth left-to-right light sweep.
/// Automatically animates via GPUI and stops as soon as the element unmounts.
pub(crate) fn shimmer_text(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    font_size: Pixels,
    base_color: u32,
    highlight_color: u32,
) -> AnyElement {
    let text = text.into();
    div()
        .flex()
        .flex_row()
        .items_center()
        .with_animation(
            id.into(),
            Animation::new(SHIMMER_CYCLE).repeat(),
            move |el, delta| {
                el.child(shimmer_text_frame(
                    text.clone(),
                    font_size,
                    base_color,
                    highlight_color,
                    delta,
                ))
            },
        )
        .into_any_element()
}

/// Renders one frame of [`shimmer_text`] driven by an external `phase` (`0.0..1.0`).
pub(crate) fn shimmer_text_frame(
    text: impl Into<SharedString>,
    font_size: Pixels,
    base_color: u32,
    highlight_color: u32,
    phase: f32,
) -> AnyElement {
    shimmer_text_frame_rgba(text, font_size, rgb(base_color), rgb(highlight_color), phase)
}

/// [`Rgba`] variant of [`shimmer_text`] driven natively by GPUI's VSync
/// animation loop, with an optional initial `phase_offset` (`0.0..1.0`) so
/// short-lived overlays start mid-sweep on Frame 0.
pub(crate) fn shimmer_text_rgba(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    font_size: Pixels,
    base: Rgba,
    highlight: Rgba,
    phase_offset: f32,
) -> AnyElement {
    let text = text.into();
    div()
        .with_animation(
            id.into(),
            Animation::new(CONNECTION_CYCLE).repeat(),
            move |el, delta| {
                el.child(shimmer_text_frame_rgba(
                    text.clone(),
                    font_size,
                    base,
                    highlight,
                    (delta + phase_offset).rem_euclid(1.0),
                ))
            },
        )
        .into_any_element()
}

/// [`Rgba`] variant of [`shimmer_text_frame`] for surfaces whose contrast is
/// derived from blended terminal foreground/background colors.
///
/// Uses a single [`StyledText`] with per-character [`HighlightStyle`] ranges so
/// kerning, spaces, CJK glyphs, and multi-word line wrapping stay completely
/// native while the luminance wave glides across the string.
pub(crate) fn shimmer_text_frame_rgba(
    text: impl Into<SharedString>,
    font_size: Pixels,
    base: Rgba,
    highlight: Rgba,
    phase: f32,
) -> AnyElement {
    let text: SharedString = text.into();
    let total_chars = text.chars().count().max(1);
    let mut highlights: Vec<(std::ops::Range<usize>, HighlightStyle)> =
        Vec::with_capacity(total_chars);

    for (idx, (byte_start, ch)) in text.char_indices().enumerate() {
        let glow = shimmer_char_glow(idx, total_chars, phase);
        if glow > 0.01 {
            let color: Hsla = blend_rgba(base, highlight, glow).into();
            highlights.push((
                byte_start..byte_start + ch.len_utf8(),
                HighlightStyle {
                    color: Some(color),
                    ..Default::default()
                },
            ));
        }
    }

    let styled = if highlights.is_empty() {
        StyledText::new(text)
    } else {
        StyledText::new(text).with_highlights(highlights)
    };

    div()
        .text_size(font_size)
        .text_color(base)
        .child(styled)
        .into_any_element()
}

/// Gaussian sweep weight (`0.0..=1.0`) for character `idx` of `len` at `phase`.
/// Sweeps across `0.0..0.74` and rests calmly for `0.74..1.0` so the sheen
/// breathes naturally instead of strobing continuously.
fn shimmer_char_glow(idx: usize, len: usize, phase: f32) -> f32 {
    let p = phase.rem_euclid(1.0);
    const SWEEP_FRACTION: f32 = 0.74;
    if p >= SWEEP_FRACTION || len == 0 {
        return 0.0;
    }
    let t = p / SWEEP_FRACTION;
    // Enter cleanly off the left edge and exit off the right edge.
    let beam_center = -0.32 + t * 1.64;
    let char_pos = (idx as f32 + 0.5) / (len as f32);
    let dist = (char_pos - beam_center) / 0.22;
    (-dist * dist).exp().clamp(0.0, 1.0)
}

// ---------------------------------------------------------------------------
// 3. Connection Overlay Signal Beacon & Comet Shimmer Rail
// ---------------------------------------------------------------------------

/// Modern 3-bar travelling signal beacon for the SSH/SFTP connection overlay,
/// driven natively by GPUI's VSync animation loop.
pub(crate) fn connection_beacon_animated(
    id: impl Into<ElementId>,
    width: f32,
    height: f32,
    color: u32,
) -> AnyElement {
    div()
        .w(px(width))
        .h(px(height))
        .flex_shrink_0()
        .with_animation(
            id.into(),
            Animation::new(BEACON_CYCLE).repeat(),
            move |el, delta| el.child(connection_beacon(width, height, color, delta)),
        )
        .into_any_element()
}

/// Paint one frame of the 3-bar travelling signal beacon at `phase` (`0.0..1.0`).
pub(crate) fn connection_beacon(width: f32, height: f32, color: u32, phase: f32) -> AnyElement {
    let base: Rgba = rgb(color);
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            const BARS: usize = 3;
            let bar_w = (w * 0.20).clamp(2.2, 4.0);
            let gap = (w - bar_w * BARS as f32) / (BARS as f32 + 1.0);
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);

            for i in 0..BARS {
                let wave = beacon_bar_intensity(i, phase);
                let bar_h = h * (0.34 + 0.62 * wave);
                let bx = ox + gap + (i as f32) * (bar_w + gap);
                let by = oy + (h - bar_h) * 0.5;
                let radius = bar_w * 0.5;

                // Soft glow behind the leading bar.
                if wave > 0.55 {
                    let halo_t = (wave - 0.55) / 0.45;
                    let pad = 1.6;
                    paint_rounded_quad(
                        window,
                        bx - pad,
                        by - pad,
                        bar_w + pad * 2.0,
                        bar_h + pad * 2.0,
                        (bar_w + pad * 2.0) * 0.5,
                        with_alpha(base, halo_t * 0.24),
                    );
                }

                paint_rounded_quad(
                    window,
                    bx,
                    by,
                    bar_w,
                    bar_h,
                    radius,
                    with_alpha(base, 0.28 + 0.72 * wave),
                );
            }
        },
    )
    .w(px(width))
    .h(px(height))
    .flex_shrink_0()
    .into_any_element()
}

/// Smooth left-to-right travelling pulse weight (`0.0..=1.0`) for bar `idx`.
fn beacon_bar_intensity(idx: usize, phase: f32) -> f32 {
    let p = phase.rem_euclid(1.0);
    let offset = (idx as f32) * 0.19;
    let angle = (p - offset) * TAU;
    let s = (0.5 + 0.5 * angle.sin()).clamp(0.0, 1.0);
    s.powf(1.8)
}

/// VSync-driven wrapper around [`connection_shimmer_rail`]. While
/// [`RailState::Active`], GPUI drives the sweeping comet beam natively at
/// display refresh rate (with a `+0.32` initial offset so even a 200ms SSH
/// handshake shows the beam gliding mid-track on Frame 0); settled states
/// render statically with zero animation overhead.
pub(crate) fn connection_shimmer_rail_animated(
    id: impl Into<ElementId>,
    accent_color: u32,
    state: RailState,
) -> AnyElement {
    if state != RailState::Active {
        return connection_shimmer_rail(accent_color, state, 0.0);
    }
    div()
        .w_full()
        .h(px(2.5))
        .with_animation(
            id.into(),
            Animation::new(CONNECTION_CYCLE).repeat(),
            move |el, delta| {
                let phase = (delta + 0.32).rem_euclid(1.0);
                el.child(connection_shimmer_rail(accent_color, RailState::Active, phase))
            },
        )
        .into_any_element()
}

/// Sleek 2.5px indeterminate comet-shimmer rail for the connection overlay.
///
/// While [`RailState::Active`], a smooth eased luminous beam sweeps across a
/// hairline track; on [`RailState::Success`] or [`RailState::Error`], the rail
/// settles cleanly to the status color.
pub(crate) fn connection_shimmer_rail(
    accent_color: u32,
    state: RailState,
    phase: f32,
) -> AnyElement {
    let track_rgba = rgba((border() << 8) | 0x55);
    let accent: Rgba = rgb(accent_color);
    let ok_rgba: Rgba = rgb(term_green());
    let err_rgba: Rgba = rgb(term_red());

    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let w = f32::from(bounds.size.width);
            let h = f32::from(bounds.size.height);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let x0 = f32::from(bounds.origin.x);
            let y0 = f32::from(bounds.origin.y);
            let r = h * 0.5;

            match state {
                RailState::Success => {
                    paint_rounded_quad(window, x0, y0, w, h, r, with_alpha(ok_rgba, 0.85));
                }
                RailState::Error => {
                    paint_rounded_quad(window, x0, y0, w, h, r, with_alpha(err_rgba, 0.72));
                }
                RailState::Active => {
                    // Subtle hairline track.
                    paint_rounded_quad(window, x0, y0, w, h, r, track_rgba);

                    // Gently eased travelling comet beam clipped cleanly to the
                    // rail bounds. Blending linear motion with cubic ease keeps
                    // the beam visibly gliding even at the start/end of a cycle
                    // (instead of stalling off-screen during fast handshakes).
                    let p = phase.rem_euclid(1.0);
                    let travel = 0.55 * p + 0.45 * ease_in_out_cubic(p);
                    let beam_w = w * 0.44;
                    let beam_left = -beam_w + travel * (w + beam_w);
                    let peak_x = beam_left + beam_w * 0.68;
                    let beam_right = beam_left + beam_w;

                    // Left rising tail: beam_left .. peak_x
                    let tail_start = beam_left.max(0.0);
                    let tail_end = peak_x.min(w);
                    if tail_end > tail_start {
                        let start_frac = ((tail_start - beam_left) / (peak_x - beam_left)).clamp(0.0, 1.0);
                        let end_frac = ((tail_end - beam_left) / (peak_x - beam_left)).clamp(0.0, 1.0);
                        let bg = linear_gradient(
                            90.0,
                            linear_color_stop(with_alpha(accent, start_frac * 0.96), 0.0),
                            linear_color_stop(with_alpha(accent, end_frac * 0.96), 1.0),
                        );
                        paint_rounded_bg(window, x0 + tail_start, y0, tail_end - tail_start, h, r, bg);
                    }

                    // Right tapering head: peak_x .. beam_right
                    let head_start = peak_x.max(0.0);
                    let head_end = beam_right.min(w);
                    if head_end > head_start {
                        let head_span = (beam_right - peak_x).max(0.001);
                        let start_frac = 1.0 - ((head_start - peak_x) / head_span).clamp(0.0, 1.0);
                        let end_frac = 1.0 - ((head_end - peak_x) / head_span).clamp(0.0, 1.0);
                        let bg = linear_gradient(
                            90.0,
                            linear_color_stop(with_alpha(accent, start_frac * 0.96), 0.0),
                            linear_color_stop(with_alpha(accent, end_frac * 0.96), 1.0),
                        );
                        paint_rounded_bg(window, x0 + head_start, y0, head_end - head_start, h, r, bg);
                    }

                    // Subtle bright specular core right around the comet peak.
                    let core_half = (w * 0.045).clamp(4.0, 14.0);
                    let c_start = (peak_x - core_half).max(0.0);
                    let c_end = (peak_x + core_half).min(w);
                    if c_end > c_start {
                        let core = blend_rgba(accent, rgb(0xffffff), 0.45);
                        paint_rounded_quad(
                            window,
                            x0 + c_start,
                            y0,
                            c_end - c_start,
                            h,
                            r,
                            with_alpha(core, 0.55),
                        );
                    }
                }
            }
        },
    )
    .w_full()
    .h(px(2.5))
    .into_any_element()
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#[inline]
fn with_alpha(mut c: Rgba, alpha: f32) -> Rgba {
    c.a = alpha.clamp(0.0, 1.0);
    c
}

#[inline]
fn blend_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

#[inline]
fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) * 0.5
    }
}

#[inline]
fn paint_rounded_quad(
    window: &mut Window,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    color: Rgba,
) {
    paint_rounded_bg(window, x, y, w, h, radius, color.into());
}

#[inline]
fn paint_rounded_bg(
    window: &mut Window,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    background: Background,
) {
    window.paint_quad(PaintQuad {
        bounds: Bounds::new(Point::new(px(x), px(y)), Size::new(px(w), px(h))),
        corner_radii: Corners::all(px(radius)),
        background,
        border_widths: (0.).into(),
        border_color: transparent_black(),
        border_style: BorderStyle::default(),
    });
}

#[cfg(test)]
mod tests {
    use super::{
        beacon_bar_intensity, ease_in_out_cubic, matrix_cell_intensity, shimmer_char_glow,
        thinking_pulse,
    };

    #[test]
    fn matrix_intensity_stays_bounded_and_varies_across_cells() {
        for step in 0..16 {
            let phase = step as f32 / 16.0;
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            for r in 0..3 {
                for c in 0..3 {
                    let v = matrix_cell_intensity(r, c, phase);
                    assert!((0.0..=1.0).contains(&v), "out of bounds: {v}");
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            }
            assert!(max_v - min_v > 0.5, "wave should maintain clear contrast");
        }
    }

    #[test]
    fn shimmer_sweep_peaks_in_active_window_and_rests_at_tail() {
        let mid_glow = shimmer_char_glow(5, 10, 0.37);
        assert!(mid_glow > 0.85, "expected peak near middle, got {mid_glow}");
        assert_eq!(shimmer_char_glow(5, 10, 0.90), 0.0);
    }

    #[test]
    fn beacon_and_easing_are_smooth_and_bounded() {
        assert_eq!(ease_in_out_cubic(0.0), 0.0);
        assert!((ease_in_out_cubic(0.5) - 0.5).abs() < 1e-6);
        assert_eq!(ease_in_out_cubic(1.0), 1.0);
        for i in 0..3 {
            let v = beacon_bar_intensity(i, 0.25);
            assert!((0.0..=1.0).contains(&v));
        }
    }

    #[test]
    fn thinking_constellation_pulses_are_staggered_and_bounded() {
        for step in 0..16 {
            let p = step as f32 / 16.0;
            let main = thinking_pulse(p, 0.0);
            let sat_a = thinking_pulse(p, 0.34);
            let sat_b = thinking_pulse(p, 0.68);
            assert!((0.0..=1.0).contains(&main));
            assert!((0.0..=1.0).contains(&sat_a));
            assert!((0.0..=1.0).contains(&sat_b));
        }
        // Main star peaks at phase 0.5 while satellite A is still rising/falling.
        assert!((thinking_pulse(0.5, 0.0) - 1.0).abs() < 1e-5);
        assert!(thinking_pulse(0.5, 0.34) < 0.6);
    }
}
