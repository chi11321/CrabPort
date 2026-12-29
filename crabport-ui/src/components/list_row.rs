//! Shared builders for the full-page sidebar list views (sessions /
//! snippets / tunnels): row containers with hover easing, favorite stars,
//! and animated group-collapse bodies.
//!
//! All three grouped views render the exact same chrome; only the row
//! *content* and the mouse handlers differ, so those come in as closures
//! while the ids, spacing, and transitions live here once.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::{Presence, PresencePhase};
use gpui_animation::preset::backdrop::BackdropDrawExt;
use gpui_animation::preset::pop::PopOriginExt;
use gpui_animation::transition::Transition;

use crate::color::*;
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, SPRING_TACTILE, Spring,
    duration_base, duration_drawer, duration_fast, duration_slower, speed_multiplier,
};

#[inline]
fn lerp_hsla(a: Hsla, b: Hsla, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    let h_from = if a.s <= 0.0 || a.l <= 0.0 || a.l >= 1.0 {
        b.h
    } else {
        a.h
    };
    let h_to = if b.s <= 0.0 || b.l <= 0.0 || b.l >= 1.0 {
        a.h
    } else {
        b.h
    };
    let mut dh = h_to - h_from;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    Hsla {
        h: (h_from + dh * t).rem_euclid(1.0),
        s: (a.s + (b.s - a.s) * t).clamp(0.0, 1.0),
        l: (a.l + (b.l - a.l) * t).clamp(0.0, 1.0),
        a: (a.a + (b.a - a.a) * t).clamp(0.0, 1.0),
    }
}

/// Monospace font family for technical readouts (host addresses, ports,
/// tunnel routes, snippet commands).
pub fn mono_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "monospace"
    }
}

/// Per-card GPU glow + surface highlight state stored in GPUI's keyed window
/// state (automatically reclaimed when the card unmounts).
struct CardGlowState {
    intensity: f32,
    highlight_t: f32,
    target_pos: Point<f32>,
    cur_pos: Point<f32>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    last_tick: Instant,
    has_pointer: bool,
    was_animating: bool,
}

impl Default for CardGlowState {
    fn default() -> Self {
        Self {
            intensity: 0.0,
            highlight_t: 0.0,
            target_pos: point(0.5, 0.5),
            cur_pos: point(0.5, 0.5),
            bounds: Rc::new(Cell::new(Bounds::default())),
            last_tick: Instant::now(),
            has_pointer: false,
            was_animating: false,
        }
    }
}

impl CardGlowState {
    #[inline]
    fn is_settled_idle(&self) -> bool {
        !self.was_animating && self.intensity == 0.0 && self.highlight_t == 0.0
    }

    fn update_pointer(&mut self, window_pos: Point<Pixels>) -> bool {
        let bounds = self.bounds.get();
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 1.0 || h <= 1.0 {
            return false;
        }
        let nx = ((f32::from(window_pos.x - bounds.origin.x)) / w).clamp(0.0, 1.0);
        let ny = ((f32::from(window_pos.y - bounds.origin.y)) / h).clamp(0.0, 1.0);
        let next = point(nx, ny);
        if !self.has_pointer {
            self.target_pos = next;
            self.cur_pos = next;
            self.has_pointer = true;
            return true;
        }
        let moved = (next.x - self.target_pos.x).abs() > 0.002
            || (next.y - self.target_pos.y).abs() > 0.002;
        if moved {
            self.target_pos = next;
        }
        moved
    }

    /// Advance glow fade progress (`[0, 1]`), surface highlight progress
    /// (`[0, 1]`), and smoothed cursor position in one pass — eliminating the
    /// need for a separate `AnimatedWrapper` (`StyleRefinement` diff) per card.
    ///
    /// Returns `(eased_intensity, eased_highlight, pos, needs_next_frame)`.
    fn tick(&mut self, active: bool) -> (f32, f32, Point<f32>, bool) {
        let now = Instant::now();
        let dt = if self.was_animating {
            now.duration_since(self.last_tick)
                .as_secs_f32()
                .clamp(0.0, 0.05)
        } else {
            // Fresh transition from settled state: start from 0 step on frame 0
            // and begin advancing on the very next VSync frame.
            0.0
        };
        self.last_tick = now;

        const FADE_IN_SECS: f32 = 0.24;
        const FADE_OUT_SECS: f32 = 0.32;
        const HIGHLIGHT_SECS: f32 = 0.06;
        let mult = crate::motion::speed_multiplier().max(0.05);

        if active {
            self.intensity = (self.intensity + dt / (FADE_IN_SECS * mult)).min(1.0);
            self.highlight_t = (self.highlight_t + dt / (HIGHLIGHT_SECS * mult)).min(1.0);
        } else {
            self.intensity = (self.intensity - dt / (FADE_OUT_SECS * mult)).max(0.0);
            self.highlight_t = (self.highlight_t - dt / (HIGHLIGHT_SECS * mult)).max(0.0);
        }

        let target_i = if active { 1.0 } else { 0.0 };
        if self.intensity == 0.0 && self.highlight_t == 0.0 && !active {
            self.has_pointer = false;
            self.cur_pos = self.target_pos;
            self.was_animating = false;
            return (0.0, 0.0, self.cur_pos, false);
        }

        if dt > 0.0 {
            let kp = 1.0 - (-dt * 18.0).exp();
            self.cur_pos.x += (self.target_pos.x - self.cur_pos.x) * kp;
            self.cur_pos.y += (self.target_pos.y - self.cur_pos.y) * kp;
            if (self.cur_pos.x - self.target_pos.x).abs() < 0.001 {
                self.cur_pos.x = self.target_pos.x;
            }
            if (self.cur_pos.y - self.target_pos.y).abs() < 0.001 {
                self.cur_pos.y = self.target_pos.y;
            }
        }

        let needs_next = (self.intensity - target_i).abs() > 0.0
            || (self.highlight_t - target_i).abs() > 0.0
            || (self.cur_pos.x - self.target_pos.x).abs() > 0.0
            || (self.cur_pos.y - self.target_pos.y).abs() > 0.0;
        self.was_animating = needs_next;

        // Cubic smoothstep for soft ease-in / ease-out.
        let p = self.intensity;
        let eased_i = p * p * (3.0 - 2.0 * p);
        let h = self.highlight_t;
        let eased_h = h * h * (3.0 - 2.0 * h);
        (eased_i, eased_h, self.cur_pos, needs_next)
    }
}

#[derive(IntoElement)]
struct GlowCard {
    card_id: ElementId,
    is_highlighted: bool,
    glow_accent: u32,
    surface: Stateful<Div>,
    on_hover: Box<dyn Fn(&bool, &mut Window, &mut App)>,
    children: Vec<AnyElement>,
}

impl RenderOnce for GlowCard {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let glow_key = ElementId::NamedChild(self.card_id.into(), "__card_glow".into());
        let glow_state = window.use_keyed_state(glow_key, cx, |_, _| CardGlowState::default());

        // Fast path for resting, non-hovered cards: avoid `Entity::update`,
        // `Instant::now()`, `mouse_position()`, inner sheen canvas, and
        // backdrop closure allocation.
        let (intensity, highlight_t, cur_pos, bounds_cell) = {
            let read = glow_state.read(cx);
            if !self.is_highlighted && read.is_settled_idle() {
                (0.0, 0.0, read.cur_pos, Rc::clone(&read.bounds))
            } else {
                let bounds_cell = Rc::clone(&read.bounds);
                let mouse_pos = window.mouse_position();
                let (intensity, highlight_t, cur_pos, needs_next_frame) =
                    glow_state.update(cx, |state, _| {
                        if self.is_highlighted
                            && !state.has_pointer
                            && state.bounds.get().contains(&mouse_pos)
                        {
                            state.update_pointer(mouse_pos);
                        }
                        state.tick(self.is_highlighted)
                    });
                if needs_next_frame {
                    window.request_animation_frame();
                }
                (intensity, highlight_t, cur_pos, bounds_cell)
            }
        };

        // Gamma-aware alpha (`intensity^2`) keeps dark-surface fade-in/out
        // perceptually smooth from 0 → full and full → 0, while scaling blur
        // radius makes the light softly bloom in and dissolve away.
        let alpha_curve = intensity * intensity;
        let blur_scale = 0.35 + 0.65 * intensity;

        let (card_bg, card_border): (Hsla, Hsla) = if highlight_t <= 0.0 {
            (rgb(surface_hover()).into(), rgb(border()).into())
        } else if highlight_t >= 1.0 {
            (
                rgb(surface_active()).into(),
                rgb(input_border_hover()).into(),
            )
        } else {
            (
                lerp_hsla(
                    rgb(surface_hover()).into(),
                    rgb(surface_active()).into(),
                    highlight_t,
                ),
                lerp_hsla(
                    rgb(border()).into(),
                    rgb(input_border_hover()).into(),
                    highlight_t,
                ),
            )
        };

        let glow_colors = (alpha_curve > 0.001).then(|| {
            let glow_rgb = self.glow_accent & 0x00FF_FFFF;
            let raw_accent: Hsla = rgb(glow_rgb).into();
            // Restrained, desaturated glow tint so the under-card light feels
            // architectural and calm rather than garish neon.
            let soft_accent = Hsla {
                s: (raw_accent.s * 0.48).min(0.45),
                l: raw_accent.l.clamp(0.50, 0.68),
                ..raw_accent
            };
            let sheen_color = Hsla {
                h: raw_accent.h,
                s: (raw_accent.s * 0.22).min(0.20),
                l: 0.88,
                a: 1.0,
            };
            (soft_accent, sheen_color)
        });

        let inner_sheen = glow_colors.map(|(_, sheen_color)| {
            canvas(
                |_bounds, _window, _cx| {},
                move |bounds, (), window, _cx| {
                    let spot_size = px(120.0);
                    let cx_px = bounds.origin.x + bounds.size.width * cur_pos.x;
                    let cy_px = bounds.origin.y + bounds.size.height * cur_pos.y;
                    let spot_bounds = Bounds::new(
                        point(cx_px - spot_size * 0.5, cy_px - spot_size * 0.5),
                        size(spot_size, spot_size),
                    );
                    window.paint_drop_shadows(
                        spot_bounds,
                        Corners::all(px(60.0)),
                        &[BoxShadow {
                            color: Hsla {
                                a: 0.055 * alpha_curve,
                                ..sheen_color
                            },
                            offset: point(px(0.0), px(0.0)),
                            blur_radius: px(38.0 * blur_scale),
                            spread_radius: px(0.0),
                            inset: false,
                        }],
                    );
                },
            )
            .absolute()
            .inset_0()
        });

        let view_id = window.current_view();
        let glow_state_for_move = glow_state;
        let on_hover = self.on_hover;

        // Emit the outer under-card glow into the enclosing `BackdropLayer`
        // (mounted once on the collection's scroll body) during `prepaint` so
        // ALL cards' glows batch cleanly underneath ALL sibling surfaces with
        // zero 1-frame lag and zero per-card backdrop `canvas` elements.
        self.surface
            .w_full()
            .bg(card_bg)
            .border_color(card_border)
            .on_hover(move |hovered, window, cx| {
                (on_hover)(hovered, window, cx);
            })
            .on_mouse_move(move |event, _window, cx| {
                let (moved, was_animating) = glow_state_for_move.update(cx, |state, _| {
                    let moved = state.update_pointer(event.position);
                    (moved, state.was_animating)
                });
                // When already animating, the next VSync frame was already
                // requested during render and will pick up the updated
                // `target_pos`; only notify when waking from a settled hover.
                if moved && !was_animating {
                    cx.notify(view_id);
                }
            })
            .when_some(inner_sheen, |el, sheen| el.child(sheen))
            .children(self.children)
            .with_backdrop_draw(move |bounds, _window, _cx| {
                bounds_cell.set(bounds);
                let (soft_accent, _) = glow_colors?;
                Some(Box::new(move |bounds, window, _cx| {
                    let card_radii = Corners::all(RADIUS_LG);
                    let dx = (cur_pos.x - 0.5) * 14.0;
                    let dy = (cur_pos.y - 0.5) * 8.0 + 3.0;

                    // Layer 1: subtle grounding elevation shadow + Layer 2:
                    // restrained directional under-card ambient aura biased
                    // toward the pointer.
                    window.paint_drop_shadows(
                        bounds,
                        card_radii,
                        &[
                            BoxShadow {
                                color: Hsla {
                                    h: 0.0,
                                    s: 0.0,
                                    l: 0.0,
                                    a: 0.28 * intensity,
                                },
                                offset: point(px(0.0), px(4.0 * intensity)),
                                blur_radius: px(16.0 * blur_scale),
                                spread_radius: px(-2.0),
                                inset: false,
                            },
                            BoxShadow {
                                color: Hsla {
                                    a: 0.16 * alpha_curve,
                                    ..soft_accent
                                },
                                offset: point(px(dx), px(dy)),
                                blur_radius: px(22.0 * blur_scale),
                                spread_radius: px(-3.0),
                                inset: false,
                            },
                        ],
                    );

                    // Layer 3: focused cursor-following radial glow orb tucked
                    // underneath the card so soft light tracks the pointer
                    // along the card's edges.
                    let orb_w = px(90.0);
                    let orb_h = px(60.0);
                    let cx_px = bounds.origin.x + bounds.size.width * cur_pos.x;
                    let cy_px = bounds.origin.y + bounds.size.height * cur_pos.y;
                    let orb_bounds = Bounds::new(
                        point(cx_px - orb_w * 0.5, cy_px - orb_h * 0.5),
                        size(orb_w, orb_h),
                    );
                    window.paint_drop_shadows(
                        orb_bounds,
                        Corners::all(px(30.0)),
                        &[BoxShadow {
                            color: Hsla {
                                a: 0.26 * alpha_curve,
                                ..soft_accent
                            },
                            offset: point(px(0.0), px(3.0)),
                            blur_radius: px(26.0 * blur_scale),
                            spread_radius: px(0.0),
                            inset: false,
                        }],
                    );
                }))
            })
    }
}

/// Termius-style elevated card container for the responsive Sessions /
/// Tunnels / Snippets grid. Rests on `surface_hover()` with a 1px hairline
/// border, and illuminates on hover with a GPU-rendered cursor-following
/// under-card glow + subtle surface sheen tinted by `glow_accent` at full
/// VSync framerate.
pub fn interactive_card<V: 'static>(
    card_id: ElementId,
    is_highlighted: bool,
    glow_accent: u32,
    entity: WeakEntity<V>,
    key: (i64, bool),
    hover_slot: fn(&mut V) -> &mut Option<(i64, bool)>,
    decorate: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    children: Vec<AnyElement>,
) -> impl IntoElement {
    let base = div()
        .id(card_id.clone())
        .relative()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap_2p5()
        .p_3()
        .rounded(RADIUS_LG)
        .bg(rgb(surface_hover()))
        .border_1()
        .border_color(rgb(border()))
        .cursor_pointer();
    let surface = decorate(base);
    GlowCard {
        card_id,
        is_highlighted,
        glow_accent,
        surface,
        on_hover: Box::new(move |hovered, _w, cx| {
            let _ = entity.update(cx, |view, cx| {
                let slot = hover_slot(view);
                if *hovered {
                    *slot = Some(key);
                } else if *slot == Some(key) {
                    *slot = None;
                }
                cx.notify();
            });
        }),
        children,
    }
}

/// Standard list-row container: the shared layout chain, then the caller's
/// interactive handlers (`decorate` — attached *before* `with_transition`
/// because the `AnimatedWrapper` doesn't forward `on_mouse_down` /
/// `on_double_click`), then hover tracking that writes into the owning
/// view's hover slot, then the eased background highlight, then `children`.
///
/// `key` is `(item_id, is_favorite_copy)` for the grouped views so the
/// favorites copy of an item and its real-group copy don't cross-highlight.
pub fn interactive_row<V: 'static>(
    row_id: ElementId,
    is_highlighted: bool,
    entity: WeakEntity<V>,
    key: (i64, bool),
    hover_slot: fn(&mut V) -> &mut Option<(i64, bool)>,
    decorate: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    children: Vec<AnyElement>,
) -> impl IntoElement {
    let base = div()
        .id(row_id.clone())
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .px_3()
        .py_2()
        .rounded(RADIUS_MD)
        .bg(rgb(bg_base()));
    decorate(base)
        .with_transition(row_id)
        .on_hover(move |hovered, _w, cx| {
            let _ = entity.update(cx, |view, cx| {
                let slot = hover_slot(view);
                if *hovered {
                    *slot = Some(key);
                } else if *slot == Some(key) {
                    *slot = None;
                }
                cx.notify();
            });
        })
        .transition_when_else(
            is_highlighted,
            duration_fast(),
            EASE_STANDARD,
            |el| el.bg(rgb(surface_active())),
            |el| el.bg(rgb(bg_base())),
        )
        .children(children)
}

#[derive(IntoElement)]
struct CardIconButton {
    id: ElementId,
    icon: &'static str,
    visible: bool,
    rest_icon_color: u32,
    hover_icon_color: u32,
    pop_target: Option<ElementId>,
    on_click: Box<dyn Fn(&mut Window, &mut App) + 'static>,
}

impl RenderOnce for CardIconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let vis_sample = Presence::new(
            ElementId::NamedChild(self.id.clone().into(), "__card_btn_vis".into()),
            self.visible,
            duration_fast(),
            SPRING_TACTILE,
        )
        .sample(window, cx);

        // When hidden and settled, keep the exact 24×24 slot with a bare div —
        // zero SVG, zero hover listeners, zero AnimatedWrapper StyleRefinement diff.
        if !vis_sample.is_mounted() {
            return div().size_6().into_any_element();
        }

        let hover_state_key =
            ElementId::NamedChild(self.id.clone().into(), "__card_btn_hovered".into());
        let hover_state = window.use_keyed_state(hover_state_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx) && self.visible;
        let view_id = window.current_view();

        let color_presence_key =
            ElementId::NamedChild(self.id.clone().into(), "__card_btn_color".into());
        let hover_t = Presence::new(
            color_presence_key,
            is_hovered,
            duration_base(),
            EASE_STANDARD,
        )
        .sample(window, cx)
        .progress;

        let rest_hsla: Hsla = rgb(self.rest_icon_color & 0x00FF_FFFF).into();
        let hover_hsla: Hsla = rgb(self.hover_icon_color & 0x00FF_FFFF).into();
        let icon_color = lerp_hsla(rest_hsla, hover_hsla, hover_t);
        let bg_color = Hsla {
            a: 0.16 * hover_t,
            ..hover_hsla
        };

        let visible = self.visible;
        let vis_p = vis_sample.progress;
        let on_click = self.on_click;

        div()
            .id(self.id)
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size_6()
            .rounded(RADIUS_SM)
            .bg(bg_color)
            .opacity(vis_p)
            .top(px((1.0 - vis_p) * 3.0))
            .on_hover(move |hovered, _w, cx| {
                hover_state.update(cx, |v, _| *v = *hovered);
                cx.notify(view_id);
            })
            .when(visible, |el| {
                el.cursor_pointer()
                    .when_some(self.pop_target, |el, target| el.pop_origin(target))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_, w, cx| {
                        cx.stop_propagation();
                        (on_click)(w, cx);
                    })
            })
            .child(svg().path(self.icon).size_3p5().text_color(icon_color))
            .into_any_element()
    }
}

/// Compact icon action button rendered inside a card's top-right action strip
/// (Edit, SFTP quick-open, etc.).
///
/// Always stays mounted so `gpui-animation` drives a crisp spring pop-up &
/// fade-in whenever the parent card is hovered, smoothly eases the icon &
/// background toward `hover_color` on hover, and optionally registers itself
/// as a `pop_origin` trigger for a modal (`pop_target`).
pub fn card_action_button(
    id: ElementId,
    icon: &'static str,
    visible: bool,
    hover_color: u32,
    pop_target: Option<&'static str>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    CardIconButton {
        id,
        icon,
        visible,
        rest_icon_color: text_muted(),
        hover_icon_color: hover_color,
        pop_target: pop_target.map(|s| ElementId::Name(s.into())),
        on_click: Box::new(on_click),
    }
}

/// Favorite star toggle at the far right of a card/row. Pops up and fades in
/// smoothly on hover, easing its icon toward warm gold on pointer hover; stays
/// visible (yellow) when already favorited so the user can see and unstar it
/// at a glance.
pub fn favorite_star(
    id_prefix: &str,
    item_id: i64,
    is_favorite_copy: bool,
    is_favorite: bool,
    visible: bool,
    on_toggle: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    let star_id = ElementId::Name(
        format!(
            "{}-star-{}{}",
            id_prefix,
            item_id,
            if is_favorite_copy { "-fav" } else { "" }
        )
        .into(),
    );
    CardIconButton {
        id: star_id,
        icon: "icons/star.svg",
        visible,
        rest_icon_color: if is_favorite {
            term_yellow()
        } else {
            text_muted()
        },
        hover_icon_color: if is_favorite {
            term_bright_yellow()
        } else {
            term_yellow()
        },
        pop_target: None,
        on_click: Box::new(move |_w, cx| on_toggle(cx)),
    }
}

/// Cached natural content height of a collapsible group body's wrapped card
/// grid so collapse/expand transitions animate to the exact responsive height.
struct GroupBodyHeight {
    measured: f32,
}

#[derive(IntoElement)]
struct CollapsibleGroupBody {
    id: ElementId,
    expanded: bool,
    card_min_width: f32,
    card_max_width: f32,
    rows: Vec<AnyElement>,
}

impl RenderOnce for CollapsibleGroupBody {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Keep duration & curve in lockstep with `group_header`'s chevron:
        // opening glides smoothly (`duration_drawer`), closing folds crisply
        // (`duration_slower`), both on `EASE_FLUID`.
        let duration = if self.expanded {
            duration_drawer()
        } else {
            duration_slower()
        };
        let sample = Presence::new(self.id.clone(), self.expanded, duration, EASE_FLUID)
            .sample(window, cx);

        let measure_key =
            ElementId::NamedChild(self.id.clone().into(), "__group_body_height".into());
        let height_state = window.use_keyed_state(measure_key, cx, |_, _| GroupBodyHeight {
            measured: 0.0,
        });

        if !sample.is_mounted() || self.rows.is_empty() {
            return div().id(self.id).into_any_element();
        }

        let probe_state = height_state.clone();
        let height_probe = canvas(
            move |bounds, _window, cx| {
                let h = f32::from(bounds.size.height);
                if h > 0.0 {
                    probe_state.update(cx, |s, _| {
                        s.measured = h;
                    });
                }
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let min_w = self.card_min_width;
        let max_w = self.card_max_width;

        // Fully expanded & settled: render at natural auto-height with no
        // `overflow_hidden` so Taffy Flexbox reflows wrapped card rows
        // synchronously in the same frame as sidebar/panel/window resizes.
        if sample.phase == PresencePhase::Present {
            return div()
                .id(self.id)
                .relative()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_x_3()
                .pt_1()
                .child(height_probe)
                .children(self.rows)
                .children(card_grid_spacers(min_w, max_w))
                .into_any_element();
        }

        // Animating (`Entering` or `Exiting`): clip to interpolated height,
        // fade smoothly ahead of the clip edge, and tuck slightly upward.
        let p = sample.progress;
        let measured = height_state.read(cx).measured;
        let target_h = (measured * p).max(0.0);
        let opacity = (p * 1.1 - 0.1).clamp(0.0, 1.0);
        let slide_y = (1.0 - p) * -8.0;

        div()
            .id(self.id)
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .h(px(target_h))
            .child(
                div()
                    .relative()
                    .top(px(slide_y))
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_x_3()
                    .pt_1()
                    .opacity(opacity)
                    .child(height_probe)
                    .children(self.rows)
                    .children(card_grid_spacers(min_w, max_w)),
            )
            .into_any_element()
    }
}

/// Collapsible group body rendered as a responsive multi-column Termius card
/// grid with smooth height, opacity, and vertical-slide easing on
/// expand/collapse. Once settled open, it switches back to natural auto-height
/// so wrapped card rows reflow freely when the window or side panels resize.
pub fn collapsible_group_body(
    id_prefix: &str,
    group_id: i64,
    expanded: bool,
    card_min_width: f32,
    card_max_width: f32,
    rows: Vec<AnyElement>,
) -> AnyElement {
    let body_id = ElementId::Name(format!("{}-group-body-{}", id_prefix, group_id).into());
    CollapsibleGroupBody {
        id: body_id,
        expanded,
        card_min_width,
        card_max_width,
        rows,
    }
    .into_any_element()
}

/// Lightly underdamped spring (`zeta ≈ 0.70`, ~4% tactile pop) used when a
/// new group, Favorites section, card, or history list row appears.
pub(crate) const SPRING_GROUP_POP: Spring = Spring::new(340.0, 26.0);

pub(crate) fn scaled_stagger(delay_ms: u64) -> Duration {
    if delay_ms == 0 {
        return Duration::ZERO;
    }
    Duration::from_millis(((delay_ms as f32) * speed_multiplier()).round() as u64)
}

/// Wrap one card inside a native Flexbox responsive grid slot so Taffy
/// computes column counts and widths synchronously on the exact same layout
/// frame as sidebar/panel/window animations (zero 1-frame lag, zero flicker).
/// Vertical spacing comes from `mb_3()` so trailing zero-height track spacers
/// add `0px` vertical height (`gap_x_3()` sets `row_gap = 0`).
fn card_grid_slot(min_w: f32, max_w: f32, card: AnyElement) -> AnyElement {
    div()
        .flex_1()
        .min_w(px(min_w))
        .max_w(px(max_w))
        .mb_3()
        .child(card)
        .into_any_element()
}

/// Zero-height trailing flex track placeholders so partial last rows (e.g.
/// 1 orphan card in a 3-column grid) keep the exact same column width as full
/// rows above them, while contributing `0px` vertical height.
fn card_grid_spacers(min_w: f32, max_w: f32) -> impl Iterator<Item = Div> {
    const MAX_TRAILING_SPACERS: usize = 8;
    (0..MAX_TRAILING_SPACERS).map(move |_| {
        div()
            .flex_1()
            .min_w(px(min_w))
            .max_w(px(max_w))
            .h_0()
    })
}

/// One card item carried into [`AnimatedGroupList`] so newly added cards
/// inside an already-open group or Favorites section can pop in individually
/// without double-animating cards inside newly appearing or expanding groups.
pub struct AnimatedCardItem {
    pub item_id: i64,
    pub is_favorite_copy: bool,
    pub element: AnyElement,
}

/// One collapsible section (header + rows) rendered inside [`AnimatedGroupList`].
pub struct GroupSectionSpec {
    pub group_id: i64,
    pub expanded: bool,
    pub compact_gap: bool,
    pub header: AnyElement,
    pub rows: Vec<AnimatedCardItem>,
}

struct CardPopState {
    started_at: Instant,
    active: bool,
}

#[derive(IntoElement)]
struct CardPopIn {
    id: ElementId,
    trigger: bool,
    card: AnyElement,
}

impl RenderOnce for CardPopIn {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = ElementId::NamedChild(self.id.into(), "__card_pop_in".into());
        let trigger = self.trigger;
        let state = window.use_keyed_state(key, cx, |_, _| CardPopState {
            started_at: Instant::now(),
            active: trigger,
        });

        // Fast path for settled cards: read-only check avoids Entity::update.
        if !trigger && !state.read(cx).active {
            return self.card;
        }

        let (active, spring_p) = state.update(cx, |s, _| {
            if trigger && !s.active {
                s.started_at = Instant::now();
                s.active = true;
            }
            if !s.active {
                return (false, 1.0);
            }
            if SPRING_GROUP_POP.is_finished(s.started_at, Duration::ZERO) {
                s.active = false;
                return (false, 1.0);
            }
            (true, SPRING_GROUP_POP.run(s.started_at, Duration::ZERO))
        });

        if !active {
            return self.card;
        }

        window.request_animation_frame();
        let opacity = spring_p.clamp(0.0, 1.0);
        let slide_y = (1.0 - spring_p) * -10.0;
        div()
            .w_full()
            .relative()
            .top(px(slide_y))
            .opacity(opacity)
            .child(self.card)
            .into_any_element()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionEntranceMode {
    Idle,
    /// First render of the page: spring pop-up at natural auto-height (no
    /// height collapse / scrollbar jump when switching sidebar tabs).
    InitialMount,
    /// Dynamically appeared while viewing the page (new group or newly
    /// rendered Favorites): unfold height `0 -> natural_h` + spring pop-out.
    PopWithHeight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntranceTrigger {
    None,
    InitialMount { delay_ms: u64 },
    PopWithHeight { delay_ms: u64 },
}

struct SectionAnimState {
    mode: SectionEntranceMode,
    started_at: Instant,
    measured_height: f32,
}

#[derive(IntoElement)]
struct AnimatedGroupSection {
    id: ElementId,
    present: bool,
    compact_gap: bool,
    trigger: EntranceTrigger,
    content: Option<(AnyElement, AnyElement)>,
}

impl RenderOnce for AnimatedGroupSection {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let presence_duration = if self.present {
            duration_drawer()
        } else {
            duration_slower()
        };
        let presence = Presence::new(
            ElementId::NamedChild(self.id.clone().into(), "__section_presence".into()),
            self.present,
            presence_duration,
            EASE_FLUID,
        )
        .sample(window, cx);

        let state_key = ElementId::NamedChild(self.id.clone().into(), "__section_anim".into());
        let trigger = self.trigger;
        let state = window.use_keyed_state(state_key, cx, |_, _| {
            let now = Instant::now();
            match trigger {
                EntranceTrigger::InitialMount { delay_ms } => SectionAnimState {
                    mode: SectionEntranceMode::InitialMount,
                    started_at: now + scaled_stagger(delay_ms),
                    measured_height: 0.0,
                },
                EntranceTrigger::PopWithHeight { delay_ms } => SectionAnimState {
                    mode: SectionEntranceMode::PopWithHeight,
                    started_at: now + scaled_stagger(delay_ms),
                    measured_height: 0.0,
                },
                EntranceTrigger::None => SectionAnimState {
                    mode: SectionEntranceMode::Idle,
                    started_at: now,
                    measured_height: 0.0,
                },
            }
        });

        if !presence.is_mounted() {
            state.update(cx, |s, _| {
                s.mode = SectionEntranceMode::Idle;
            });
            return div().into_any_element();
        }

        // Smoothly collapse height back to 0 when the virtual Favorites
        // section disappears (e.g. unstarring the last item).
        if presence.phase == PresencePhase::Exiting || self.content.is_none() {
            let measured = state.update(cx, |s, _| {
                s.mode = SectionEntranceMode::Idle;
                s.measured_height
            });
            let p = presence.progress;
            let target_h = (measured * p).max(0.0);
            let opacity = (p * p).clamp(0.0, 1.0);
            return div()
                .id(self.id)
                .w_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .h(px(target_h))
                .opacity(opacity)
                .into_any_element();
        }

        let Some((header, body)) = self.content else {
            return div().into_any_element();
        };

        let (mode, started_at, measured_height) = state.update(cx, |s, _| {
            let now = Instant::now();
            match trigger {
                EntranceTrigger::InitialMount { delay_ms } => {
                    s.mode = SectionEntranceMode::InitialMount;
                    s.started_at = now + scaled_stagger(delay_ms);
                }
                EntranceTrigger::PopWithHeight { delay_ms } => {
                    s.mode = SectionEntranceMode::PopWithHeight;
                    s.started_at = now + scaled_stagger(delay_ms);
                }
                EntranceTrigger::None => {}
            }
            (s.mode, s.started_at, s.measured_height)
        });

        let probe_state = state.clone();
        let height_probe = canvas(
            move |bounds, _window, cx| {
                let h = f32::from(bounds.size.height);
                if h > 0.0 {
                    probe_state.update(cx, |s, _| {
                        s.measured_height = h;
                    });
                }
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let make_inner = |header: AnyElement, body: AnyElement| {
            div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .when_else(self.compact_gap, |d| d.gap_1(), |d| d.gap_2())
                .pb_2()
                .child(height_probe)
                .child(header)
                .child(body)
        };

        match mode {
            SectionEntranceMode::InitialMount => {
                let finished = SPRING_GROUP_POP.is_finished(started_at, Duration::ZERO);
                if finished {
                    state.update(cx, |s, _| {
                        s.mode = SectionEntranceMode::Idle;
                    });
                    return make_inner(header, body).id(self.id).into_any_element();
                }
                window.request_animation_frame();
                let spring_p = SPRING_GROUP_POP.run(started_at, Duration::ZERO);
                let opacity = spring_p.clamp(0.0, 1.0);
                let slide_y = (1.0 - spring_p) * 12.0;
                make_inner(header, body)
                    .id(self.id)
                    .top(px(slide_y))
                    .opacity(opacity)
                    .into_any_element()
            }
            SectionEntranceMode::PopWithHeight => {
                let height_duration = duration_drawer();
                let (height_p, height_done) = if presence.phase == PresencePhase::Entering {
                    (presence.progress, false)
                } else {
                    (
                        EASE_FLUID.run(started_at, height_duration),
                        EASE_FLUID.is_finished(started_at, height_duration),
                    )
                };
                let spring_done = SPRING_GROUP_POP.is_finished(started_at, Duration::ZERO);
                if height_done && spring_done {
                    state.update(cx, |s, _| {
                        s.mode = SectionEntranceMode::Idle;
                    });
                    return make_inner(header, body).id(self.id).into_any_element();
                }

                window.request_animation_frame();
                let spring_p = SPRING_GROUP_POP.run(started_at, Duration::ZERO);
                let opacity = (spring_p * 1.15 - 0.1).clamp(0.0, 1.0);
                let slide_y = (1.0 - spring_p) * -14.0;

                if height_done {
                    // Height has reached 100%; release `overflow_hidden` so the
                    // final sub-pixel spring settle never gets clipped.
                    make_inner(header, body)
                        .id(self.id)
                        .top(px(slide_y))
                        .opacity(opacity)
                        .into_any_element()
                } else {
                    let target_h = (measured_height * height_p).max(0.0);
                    div()
                        .id(self.id)
                        .w_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .h(px(target_h))
                        .child(
                            make_inner(header, body)
                                .flex_shrink_0()
                                .top(px(slide_y))
                                .opacity(opacity),
                        )
                        .into_any_element()
                }
            }
            SectionEntranceMode::Idle => {
                // Favorites could still be reversing mid-exit (`Entering`).
                if presence.phase == PresencePhase::Entering {
                    let target_h = (measured_height * presence.progress).max(0.0);
                    let opacity = (presence.progress * 1.15 - 0.1).clamp(0.0, 1.0);
                    return div()
                        .id(self.id)
                        .w_full()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .h(px(target_h))
                        .child(make_inner(header, body).flex_shrink_0().opacity(opacity))
                        .into_any_element();
                }
                make_inner(header, body).id(self.id).into_any_element()
            }
        }
    }
}

/// Tracks which groups and cards have already been rendered in a grouped list
/// view so newly appearing groups, newly rendered Favorites sections, and
/// newly added cards each play a crisp pop-out entrance animation.
struct ViewEntranceState {
    initialized: bool,
    seen_groups: HashSet<i64>,
    seen_cards: HashSet<(i64, bool)>,
    ungrouped_started_at: Instant,
    ungrouped_mount_active: bool,
}

/// Animated container for a grouped card list (ungrouped cards + virtual
/// Favorites section + collapsible real group sections).
#[derive(IntoElement)]
pub struct AnimatedGroupList {
    pub id_prefix: &'static str,
    pub favorites_group_id: i64,
    pub card_min_width: f32,
    pub card_max_width: f32,
    pub ungrouped: Vec<AnimatedCardItem>,
    pub favorites: Option<GroupSectionSpec>,
    pub groups: Vec<GroupSectionSpec>,
}

impl RenderOnce for AnimatedGroupList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_key = ElementId::Name(format!("{}-list-entrance", self.id_prefix).into());
        let state = window.use_keyed_state(state_key, cx, |_, _| ViewEntranceState {
            initialized: false,
            seen_groups: HashSet::new(),
            seen_cards: HashSet::new(),
            ungrouped_started_at: Instant::now(),
            ungrouped_mount_active: true,
        });

        let mut current_groups: HashSet<i64> = HashSet::with_capacity(self.groups.len() + 1);
        let mut current_cards: HashSet<(i64, bool)> =
            HashSet::with_capacity(self.ungrouped.len() + self.groups.len() * 2);

        for item in &self.ungrouped {
            current_cards.insert((item.item_id, item.is_favorite_copy));
        }
        if let Some(ref fav) = self.favorites {
            current_groups.insert(fav.group_id);
            for item in &fav.rows {
                current_cards.insert((item.item_id, item.is_favorite_copy));
            }
        }
        for group in &self.groups {
            current_groups.insert(group.group_id);
            for item in &group.rows {
                current_cards.insert((item.item_id, item.is_favorite_copy));
            }
        }

        let (was_initialized, newly_appeared_groups, newly_appeared_cards, ungrouped_anim) =
            state.update(cx, |s, _| {
                let was_init = s.initialized;
                let new_groups: HashSet<i64> = if was_init {
                    current_groups
                        .iter()
                        .copied()
                        .filter(|gid| !s.seen_groups.contains(gid))
                        .collect()
                } else {
                    HashSet::new()
                };
                let new_cards: HashSet<(i64, bool)> = if was_init {
                    current_cards
                        .iter()
                        .copied()
                        .filter(|key| !s.seen_cards.contains(key))
                        .collect()
                } else {
                    HashSet::new()
                };

                s.initialized = true;
                s.seen_groups = current_groups;
                s.seen_cards = current_cards;

                let ungrouped_p = if s.ungrouped_mount_active {
                    if SPRING_GROUP_POP.is_finished(s.ungrouped_started_at, Duration::ZERO) {
                        s.ungrouped_mount_active = false;
                        None
                    } else {
                        Some(SPRING_GROUP_POP.run(s.ungrouped_started_at, Duration::ZERO))
                    }
                } else {
                    None
                };

                (was_init, new_groups, new_cards, ungrouped_p)
            });

        let id_prefix = self.id_prefix;
        let card_min_width = self.card_min_width;
        let card_max_width = self.card_max_width;
        let wrap_card = |item: AnimatedCardItem, suppress_pop: bool| -> AnyElement {
            let key = (item.item_id, item.is_favorite_copy);
            let trigger = !suppress_pop && newly_appeared_cards.contains(&key);
            let pop_id = ElementId::Name(
                format!(
                    "{}-card-pop-{}{}",
                    id_prefix,
                    item.item_id,
                    if item.is_favorite_copy { "-fav" } else { "" }
                )
                .into(),
            );
            let card = CardPopIn {
                id: pop_id,
                trigger,
                card: item.element,
            }
            .into_any_element();
            card_grid_slot(card_min_width, card_max_width, card)
        };

        // --- Ungrouped rows ---
        let ungrouped_el = (!self.ungrouped.is_empty()).then(|| {
            let cards: Vec<AnyElement> = self
                .ungrouped
                .into_iter()
                .map(|item| wrap_card(item, false))
                .collect();
            let mut grid = div()
                .w_full()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_x_3()
                .pb_1()
                .children(cards)
                .children(card_grid_spacers(card_min_width, card_max_width));
            if let Some(p) = ungrouped_anim {
                window.request_animation_frame();
                grid = grid
                    .relative()
                    .top(px((1.0 - p) * 12.0))
                    .opacity(p.clamp(0.0, 1.0));
            }
            grid
        });

        let mut mount_stagger_idx: u64 = u64::from(ungrouped_el.is_some());
        let mut new_group_stagger_idx: u64 = 0;

        // --- Virtual Favorites section (always mounted so enter + exit animate) ---
        let fav_present = self.favorites.is_some();
        let fav_newly_appeared =
            fav_present && newly_appeared_groups.contains(&self.favorites_group_id);
        let fav_trigger = if !was_initialized && fav_present {
            let delay_ms = (mount_stagger_idx.min(4)) * 22;
            mount_stagger_idx += 1;
            EntranceTrigger::InitialMount { delay_ms }
        } else if fav_newly_appeared {
            let delay_ms = (new_group_stagger_idx.min(4)) * 32;
            new_group_stagger_idx += 1;
            EntranceTrigger::PopWithHeight { delay_ms }
        } else {
            EntranceTrigger::None
        };

        let fav_content = self.favorites.map(|spec| {
            let rows: Vec<AnyElement> = spec
                .rows
                .into_iter()
                .map(|item| wrap_card(item, fav_newly_appeared))
                .collect();
            let body = collapsible_group_body(
                id_prefix,
                spec.group_id,
                spec.expanded,
                card_min_width,
                card_max_width,
                rows,
            );
            (spec.header, body)
        });

        let favorites_section = AnimatedGroupSection {
            id: ElementId::Name(
                format!("{}-section-{}", id_prefix, self.favorites_group_id).into(),
            ),
            present: fav_present,
            compact_gap: false,
            trigger: fav_trigger,
            content: fav_content,
        };

        // --- Real group sections ---
        let mut rendered_groups: Vec<AnyElement> = Vec::with_capacity(self.groups.len());
        for spec in self.groups {
            let newly_appeared = newly_appeared_groups.contains(&spec.group_id);
            let trigger = if !was_initialized {
                let delay_ms = (mount_stagger_idx.min(4)) * 22;
                mount_stagger_idx += 1;
                EntranceTrigger::InitialMount { delay_ms }
            } else if newly_appeared {
                let delay_ms = (new_group_stagger_idx.min(4)) * 32;
                new_group_stagger_idx += 1;
                EntranceTrigger::PopWithHeight { delay_ms }
            } else {
                EntranceTrigger::None
            };

            let rows: Vec<AnyElement> = spec
                .rows
                .into_iter()
                .map(|item| wrap_card(item, newly_appeared))
                .collect();
            let body = collapsible_group_body(
                id_prefix,
                spec.group_id,
                spec.expanded,
                card_min_width,
                card_max_width,
                rows,
            );
            rendered_groups.push(
                AnimatedGroupSection {
                    id: ElementId::Name(
                        format!("{}-section-{}", id_prefix, spec.group_id).into(),
                    ),
                    present: true,
                    compact_gap: spec.compact_gap,
                    trigger,
                    content: Some((spec.header, body)),
                }
                .into_any_element(),
            );
        }

        div()
            .w_full()
            .flex()
            .flex_col()
            .when_some(ungrouped_el, |el, grid| el.child(grid))
            .child(favorites_section)
            .children(rendered_groups)
    }
}

/// Wrap an `Option<Rc<dyn Fn(i64, ...)>>` callback with a fixed id into a
/// plain `Fn(&mut Window, &mut App)` closure — the shape every row builder
/// needs for its menu items.
pub fn bind_id_callback(
    cb: Option<Rc<dyn Fn(i64, &mut Window, &mut App)>>,
    id: i64,
) -> impl Fn(&mut Window, &mut App) + 'static {
    move |w, cx| {
        if let Some(ref cb) = cb {
            cb(id, w, cx);
        }
    }
}
