//! Shared builders for the full-page sidebar list views (sessions /
//! snippets / tunnels): row containers with hover easing, favorite stars,
//! and animated group-collapse bodies.
//!
//! All three grouped views render the exact same chrome; only the row
//! *content* and the mouse handlers differ, so those come in as closures
//! while the ids, spacing, and transitions live here once.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::lerp_hsla;
use gpui_animation::presence::Presence;
use gpui_animation::preset::backdrop::BackdropDrawExt;
use gpui_animation::preset::pop::PopOriginExt;

use crate::color::*;
use crate::motion::{
    EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, SPRING_TACTILE, Spring,
    duration_base, duration_fast, speed_multiplier,
};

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
    /// (`[0, 1]`), and smoothed cursor position in one pass 鈥?eliminating the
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
        // perceptually smooth from 0 鈫?full and full 鈫?0, while scaling blur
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
/// interactive handlers (`decorate` 鈥?attached *before* `with_transition`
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

        // When hidden and settled, keep the exact 24脳24 slot with a bare div 鈥?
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


/// Lightly underdamped spring (`zeta 鈮?0.70`, ~4% tactile pop) used when a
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

/// plain `Fn(&mut Window, &mut App)` closure 鈥?the shape every row builder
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
