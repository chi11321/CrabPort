//! # Tooltip
//!
//! A global, reusable tooltip overlay with spring enter/exit choreography,
//! warm-switch position gliding, exact layout measurement, and CJK-aware
//! viewport clamping.
//!
//! Trigger it from any element's `on_hover` (and optionally `dismiss` on
//! `on_click` so clicking an action button doesn't leave a stale tooltip
//! floating over an opened menu or shifted layout):
//!
//! ```ignore
//! .on_hover(move |hovered, w, cx| {
//!     tooltip.update(cx, |t, cx| {
//!         if *hovered {
//!             t.show("My tooltip".to_string(), w.mouse_position(), cx);
//!         } else {
//!             t.hide(cx);
//!         }
//!     });
//! })
//! ```

use std::time::{Duration, Instant};

use gpui::*;
use gpui_animation::presence::{Presence, PresencePhase};
use gpui_animation::transition::Transition;

use crate::color::{command_bg, command_border, text_primary};
use crate::motion::{EASE_FLUID, RADIUS_MD, SPRING_POPOVER};

/// Cold delay before showing a tooltip (ms). Keeps casual cursor sweeps quiet.
const TOOLTIP_COLD_DELAY_MS: u64 = 380;
/// Shortened delay (ms) when switching directly between adjacent tooltips.
const TOOLTIP_WARM_DELAY_MS: u64 = 70;
/// Window after closing (ms) during which a new hover still counts as warm.
const TOOLTIP_WARM_WINDOW_MS: u64 = 350;
/// Nominal enter duration passed to `Presence` (spring settles by physics).
const TOOLTIP_ENTER_MS: u64 = 180;
/// Exit fade-out duration (ms), scaled automatically by `gpui-animation`'s
/// global `time_scale`.
const TOOLTIP_EXIT_MS: u64 = 120;
/// Sub-millisecond guard so an adjacent element's `on_hover(false)` firing in
/// the exact same synchronous mouse-move dispatch as the new element's
/// `on_hover(true)` (e.g. moving right-to-left across toolbar buttons) cannot
/// cancel the newly requested tooltip.
const SAME_DISPATCH_GUARD_US: u128 = 500;
/// If the live cursor has moved farther than this (px) from the hover-entry
/// coordinate by the time the show delay elapses, abort the stale reveal.
const MAX_STALE_DRIFT_PX: f32 = 56.0;
/// Maximum distance (px) between consecutive anchors that smoothly glides
/// with a spring; farther jumps snap directly to the new anchor.
const MAX_GLIDE_DISTANCE_PX: f32 = 220.0;

/// Minimum breathing room (px) between the tooltip and any window edge.
const EDGE_MARGIN: f32 = 8.0;
/// Vertical gap (px) below the cursor tip (clears the standard pointer tail).
const OFFSET_BELOW: f32 = 20.0;
/// Vertical gap (px) above the cursor tip when flipped near the bottom edge.
const OFFSET_ABOVE: f32 = 10.0;
/// Vertical directional glide distance (px) during enter/exit.
const GLIDE_DISTANCE_PX: f32 = 6.0;

pub struct TooltipController {
    state: Option<TooltipState>,
    generation: u64,
    revision: u64,
    last_show_at: Option<Instant>,
    last_closed_at: Option<Instant>,
}

#[derive(Clone)]
struct TooltipState {
    text: SharedString,
    /// Anchor in window coordinates (updated to live `window.mouse_position()`
    /// on reveal so tooltips don't open at stale hover-entry edge pixels).
    position: Point<Pixels>,
    open: bool,
    revision: u64,
    /// Set to `true` when the delay timer fires so `render` snaps `position`
    /// to the live cursor (or cancels if the cursor already moved away).
    needs_live_snap: bool,
}

#[derive(Clone, Default)]
struct MeasuredTooltip {
    text: SharedString,
    width: f32,
    height: f32,
}

#[derive(Clone)]
struct TooltipPosAnim {
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
    cur_x: f32,
    cur_y: f32,
    start_at: Instant,
    revision: u64,
    running: bool,
    initialized: bool,
}

impl Default for TooltipPosAnim {
    fn default() -> Self {
        Self {
            from_x: 0.0,
            from_y: 0.0,
            to_x: 0.0,
            to_y: 0.0,
            cur_x: 0.0,
            cur_y: 0.0,
            start_at: Instant::now(),
            revision: 0,
            running: false,
            initialized: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TooltipLayout {
    x: f32,
    y: f32,
    placed_above: bool,
}

impl TooltipController {
    pub fn new() -> Self {
        Self {
            state: None,
            generation: 0,
            revision: 0,
            last_show_at: None,
            last_closed_at: None,
        }
    }

    /// Show a tooltip near `position` after a short delay (380ms cold, 70ms
    /// warm when switching directly between adjacent controls). Any pending
    /// or active tooltip is replaced cleanly.
    pub fn show(&mut self, text: String, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let gen_id = self.generation;
        let now = Instant::now();
        self.last_show_at = Some(now);

        let is_warm = self.state.as_ref().is_some_and(|s| s.open)
            || self
                .last_closed_at
                .is_some_and(|closed| now.duration_since(closed) <= Duration::from_millis(TOOLTIP_WARM_WINDOW_MS));
        let delay_ms = if is_warm {
            TOOLTIP_WARM_DELAY_MS
        } else {
            TOOLTIP_COLD_DELAY_MS
        };

        let entity = cx.entity().downgrade();
        let text: SharedString = text.into();
        cx.spawn(async move |_this, cx| {
            smol::Timer::after(Duration::from_millis(delay_ms)).await;
            let _ = entity.update(cx, |this, cx| {
                if this.generation != gen_id {
                    return;
                }
                this.revision = this.revision.wrapping_add(1);
                this.state = Some(TooltipState {
                    text: text.clone(),
                    position,
                    open: true,
                    revision: this.revision,
                    needs_live_snap: true,
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Hide the tooltip from an `on_hover(false)` callback.
    ///
    /// Ignores a stale `hide()` that fires within the exact same synchronous
    /// mouse-move dispatch as a newly triggered `show()` (which happens when
    /// moving right-to-left across adjacent sibling buttons in GPUI).
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if let Some(last_show) = self.last_show_at {
            if last_show.elapsed().as_micros() < SAME_DISPATCH_GUARD_US {
                return;
            }
        }
        self.dismiss(cx);
    }

    /// Unconditionally dismiss the tooltip (and cancel any pending reveal).
    /// Call from `on_click` handlers so clicking a button doesn't leave a
    /// stale tooltip floating over an opened menu or changed layout.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(s) = self.state.as_mut() {
            if s.open {
                s.open = false;
                self.last_closed_at = Some(Instant::now());
                cx.notify();
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.is_some()
    }
}

impl Render for TooltipController {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Resolve live cursor snap BEFORE sampling `Presence` so a stale
        // reveal (where the mouse already flew away) cancels silently without
        // flashing even a single frame.
        if let Some(state) = self.state.as_mut() {
            if state.open && state.needs_live_snap {
                state.needs_live_snap = false;
                let live = window.mouse_position();
                let dx = f32::from(live.x) - f32::from(state.position.x);
                let dy = f32::from(live.y) - f32::from(state.position.y);
                if dx.hypot(dy) > MAX_STALE_DRIFT_PX {
                    state.open = false;
                } else {
                    state.position = live;
                }
            }
        }

        let open = self.state.as_ref().is_some_and(|s| s.open);

        // Always sample `Presence` unconditionally so its keyed state exists
        // on idle frames (`present = false`, zero frames requested) and thus
        // animates `0.0 -> 1.0` smoothly on the very first frame `open` flips
        // to `true`.
        let presence_id = ElementId::Name("crabport-tooltip-presence".into());
        let presence = if open {
            Presence::new(
                presence_id,
                true,
                Duration::from_millis(TOOLTIP_ENTER_MS),
                SPRING_POPOVER,
            )
            .sample(window, cx)
        } else {
            Presence::new(
                presence_id,
                false,
                Duration::from_millis(TOOLTIP_EXIT_MS),
                EASE_FLUID,
            )
            .sample(window, cx)
        };

        let pos_anim = window.use_keyed_state(
            ElementId::Name("crabport-tooltip-pos-anim".into()),
            cx,
            |_, _| TooltipPosAnim::default(),
        );

        let measured_state = window.use_keyed_state(
            ElementId::Name("crabport-tooltip-measured".into()),
            cx,
            |_, _| MeasuredTooltip::default(),
        );

        if !presence.is_mounted() || matches!(presence.phase, PresencePhase::Absent) {
            if !open {
                self.state = None;
            }
            pos_anim.update(cx, |a, _| {
                a.initialized = false;
                a.running = false;
            });
            return div().absolute().size_0().into_any_element();
        }

        let Some(state) = self.state.clone() else {
            return div().absolute().size_0().into_any_element();
        };

        let measured = measured_state.read(cx).clone();
        let tooltip_size = if measured.text == state.text && measured.width > 0.0 && measured.height > 0.0 {
            size(px(measured.width), px(measured.height))
        } else {
            estimate_tooltip_size(&state.text)
        };

        let viewport = window.viewport_size();
        let layout = compute_tooltip_layout(state.position, tooltip_size, viewport);

        // Smoothly glide position on warm switches between adjacent controls;
        // snap cleanly on cold open, far jumps, or first-frame measurement
        // refinement.
        let (cur_x, cur_y, pos_running) = pos_anim.update(cx, |a, _| {
            if a.running {
                let raw = SPRING_POPOVER.run(a.start_at, Duration::ZERO);
                if SPRING_POPOVER.is_finished(a.start_at, Duration::ZERO) {
                    a.cur_x = a.to_x;
                    a.cur_y = a.to_y;
                    a.running = false;
                } else {
                    a.cur_x = a.from_x + (a.to_x - a.from_x) * raw;
                    a.cur_y = a.from_y + (a.to_y - a.from_y) * raw;
                }
            }

            if !a.initialized {
                a.cur_x = layout.x;
                a.cur_y = layout.y;
                a.to_x = layout.x;
                a.to_y = layout.y;
                a.revision = state.revision;
                a.initialized = true;
                a.running = false;
            } else if a.revision != state.revision {
                let dist = (layout.x - a.cur_x).hypot(layout.y - a.cur_y);
                a.revision = state.revision;
                if dist > 1.0 && dist < MAX_GLIDE_DISTANCE_PX {
                    a.from_x = a.cur_x;
                    a.from_y = a.cur_y;
                    a.to_x = layout.x;
                    a.to_y = layout.y;
                    a.start_at = Instant::now();
                    a.running = true;
                } else {
                    a.cur_x = layout.x;
                    a.cur_y = layout.y;
                    a.to_x = layout.x;
                    a.to_y = layout.y;
                    a.running = false;
                }
            } else if (a.to_x - layout.x).abs() > 0.5 || (a.to_y - layout.y).abs() > 0.5 {
                // Exact prepaint measurement refinement (or window resize) for
                // the same tooltip revision.
                a.to_x = layout.x;
                a.to_y = layout.y;
                if !a.running {
                    a.cur_x = layout.x;
                    a.cur_y = layout.y;
                }
            }

            (a.cur_x, a.cur_y, a.running)
        });

        if pos_running {
            window.request_animation_frame();
        }

        // Directional vertical glide: emerge downward from the cursor when
        // placed below, or upward from the button when flipped above.
        let p = presence.progress;
        let glide_y = if layout.placed_above {
            (1.0 - p) * GLIDE_DISTANCE_PX
        } else {
            -(1.0 - p) * GLIDE_DISTANCE_PX
        };

        let text = state.text;
        let text_for_measure = text.clone();
        let measure_probe = canvas(
            move |bounds, window, cx| {
                let new_w = f32::from(bounds.size.width);
                let new_h = f32::from(bounds.size.height);
                if new_w > 0.0 && new_h > 0.0 {
                    let changed = measured_state.update(cx, |m, _| {
                        let diff = (m.width - new_w).abs() > 0.5
                            || (m.height - new_h).abs() > 0.5
                            || m.text != text_for_measure;
                        if diff {
                            m.text = text_for_measure.clone();
                            m.width = new_w;
                            m.height = new_h;
                        }
                        diff
                    });
                    if changed {
                        window.request_animation_frame();
                    }
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        // Full-viewport non-occluding overlay layer (matching other global
        // overlays in `app-root`) so `top`/`left` are always in exact window
        // coordinates and never steal pointer hover from buttons underneath.
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(
                div()
                    .id(ElementId::Name("crabport-tooltip".into()))
                    .absolute()
                    .top(px(cur_y + glide_y))
                    .left(px(cur_x))
                    .bg(rgb(command_bg()))
                    .border_1()
                    .border_color(rgb(command_border()))
                    .rounded(RADIUS_MD)
                    .shadow_md()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(text_primary()))
                    .whitespace_nowrap()
                    .opacity(p)
                    .child(text)
                    .child(measure_probe),
            )
            .into_any_element()
    }
}

/// Returns `true` for wide East Asian / fullwidth code points whose glyph
/// advance is roughly double an ASCII character's width.
fn is_wide_char(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFF
    )
}

/// Frame-0 size estimate used only before the `canvas` prepaint probe records
/// the exact rendered dimensions (while opacity is still ~0).
fn estimate_tooltip_size(text: &str) -> Size<Pixels> {
    const ASCII_W: f32 = 6.8;
    const WIDE_W: f32 = 12.2;
    const PAD_X: f32 = 18.0; // px(8) * 2 + 2px border
    const TOOLTIP_H: f32 = 26.0; // text_xs + py(4) * 2 + 2px border

    let text_w: f32 = text
        .chars()
        .map(|c| if is_wide_char(c) { WIDE_W } else { ASCII_W })
        .sum();
    size(px((text_w + PAD_X).max(32.0)), px(TOOLTIP_H))
}

/// Compute viewport-clamped tooltip position centered horizontally over
/// `anchor`, preferring below the cursor and flipping cleanly above when near
/// the bottom edge.
fn compute_tooltip_layout(
    anchor: Point<Pixels>,
    tooltip_size: Size<Pixels>,
    viewport: Size<Pixels>,
) -> TooltipLayout {
    let win_w = f32::from(viewport.width);
    let win_h = f32::from(viewport.height);
    let tip_w = f32::from(tooltip_size.width);
    let tip_h = f32::from(tooltip_size.height);
    let ax = f32::from(anchor.x);
    let ay = f32::from(anchor.y);

    let max_x = (win_w - tip_w - EDGE_MARGIN).max(EDGE_MARGIN);
    let x = (ax - tip_w * 0.5).clamp(EDGE_MARGIN, max_x);

    let y_below = ay + OFFSET_BELOW;
    let (y, placed_above) = if y_below + tip_h + EDGE_MARGIN <= win_h {
        (y_below.max(EDGE_MARGIN), false)
    } else {
        let max_y = (win_h - tip_h - EDGE_MARGIN).max(EDGE_MARGIN);
        ((ay - tip_h - OFFSET_ABOVE).clamp(EDGE_MARGIN, max_y), true)
    };

    TooltipLayout { x, y, placed_above }
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size};

    use super::{EDGE_MARGIN, compute_tooltip_layout, estimate_tooltip_size};

    #[test]
    fn cjk_width_estimate_avoids_utf8_byte_inflation() {
        let cjk = estimate_tooltip_size("切换侧边栏面板");
        let w = f32::from(cjk.width);
        // 7 CJK chars * ~12.2px + 18px padding ≈ 103px (old byte-based math
        // produced 21 * 7 + 16 = 163px).
        assert!(w > 95.0 && w < 115.0, "unexpected CJK width estimate: {w}");

        let ascii = estimate_tooltip_size("Split right");
        let aw = f32::from(ascii.width);
        assert!(aw > 80.0 && aw < 105.0, "unexpected ASCII width estimate: {aw}");
    }

    #[test]
    fn layout_centers_and_clamps_all_edges() {
        let vp = size(px(1280.0), px(800.0));
        let tip = size(px(100.0), px(26.0));

        // Center of window: centered below cursor.
        let mid = compute_tooltip_layout(point(px(640.0), px(300.0)), tip, vp);
        assert!((mid.x - 590.0).abs() < 0.01);
        assert!((mid.y - 320.0).abs() < 0.01);
        assert!(!mid.placed_above);

        // Bottom-right toolbar: clamped 8px from right edge, flipped above cursor.
        let br = compute_tooltip_layout(point(px(1260.0), px(788.0)), tip, vp);
        assert!((br.x - 1172.0).abs() < 0.01);
        assert!((br.y - 752.0).abs() < 0.01);
        assert!(br.placed_above);

        // Far-left edge: clamped 8px from left edge.
        let left = compute_tooltip_layout(point(px(12.0), px(120.0)), tip, vp);
        assert!((left.x - EDGE_MARGIN).abs() < 0.01);
        assert!(!left.placed_above);
    }
}
