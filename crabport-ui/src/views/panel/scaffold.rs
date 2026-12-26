//! Shared scaffolding for the right-hand list panels (snippets / tunnels /
//! command history): search + scroll + hover state, the panel body shell,
//! and the ghost icon-button used in rows and toolbars.
//!
//! Everything here is a behavior-preserving extraction from the three
//! sibling panels ([`super::snippets_panel`], [`super::tunnels_panel`],
//! [`super::history_command_panel`]). Element ids, transition ids, and the
//! builder-call order that matters (styles before `with_transition`;
//! handlers the `AnimatedWrapper` does not forward — e.g. `on_mouse_down` —
//! attached before it) are kept exactly as they were, since animation and
//! scroll state are keyed by those ids.

use std::f32::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::{AnimatedWrapper, TransitionExt};
use gpui_animation::presence::Presence;
use gpui_component::VirtualListScrollHandle;
use gpui_component::input::InputState;
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use rust_i18n::t;

use crate::color::*;
use crate::components::input::StyledInput;
use crate::components::list_row::mono_font;
use crate::components::tooltip::TooltipController;
use crate::motion::{
    EASE_OUT, EASE_STANDARD, RADIUS_MD, RADIUS_SM, SPRING_TACTILE, duration_base, duration_fast,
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

/// Common list-panel view state: the lazily-created search input, the
/// current query, the virtual-list scroll handle, and the hovered row.
///
/// Panels that keep per-tab view state (tunnels) leave `search_query` /
/// `hovered_row` at their defaults and store those per tab instead — the
/// [`PanelListState::ensure_search_input`] callback decides where a query
/// write lands.
pub struct PanelListState {
    /// Search input state (lazily initialized on the first `set_state`
    /// call, which is the first moment a `Window` is available).
    pub search_input: Option<Entity<InputState>>,
    /// Current search query (single-list panels only).
    pub search_query: String,
    /// Scroll handle for the virtual list + custom scrollbar.
    pub scroll_handle: VirtualListScrollHandle,
    /// Index (into the filtered list) of the hovered row, if any
    /// (single-list panels only).
    pub hovered_row: Option<usize>,
}

impl Default for PanelListState {
    fn default() -> Self {
        Self {
            search_input: None,
            search_query: String::new(),
            scroll_handle: VirtualListScrollHandle::new(),
            hovered_row: None,
        }
    }
}

impl PanelListState {
    /// Lazily create the search [`InputState`] on the first `set_state` call
    /// (the panel constructors have no `Window`), and subscribe to its
    /// `Change` events, re-filtering on every keystroke. `on_query` receives
    /// the new query text and decides where to store it (the panel's own
    /// [`PanelListState::search_query`], or per-tab state) and whether to
    /// `notify`.
    pub fn ensure_search_input<V: 'static>(
        &mut self,
        placeholder_key: &'static str,
        on_query: fn(&mut V, String, &mut Context<V>),
        window: &mut Window,
        cx: &mut Context<V>,
    ) {
        if self.search_input.is_none() {
            let entity = cx
                .new(|cx| InputState::new(window, cx).placeholder(t!(placeholder_key).to_string()));
            cx.subscribe(
                &entity,
                move |this, input, event: &gpui_component::input::InputEvent, cx| {
                    if let gpui_component::input::InputEvent::Change { .. } = event {
                        let query = input.read(cx).value().to_string();
                        on_query(this, query, cx);
                    }
                },
            )
            .detach();
            self.search_input = Some(entity);
        }
    }
}

/// Case-insensitive substring filter over `items`, returning indices into
/// the original list so rows can be cloned out cheaply. The query is
/// trimmed + lowercased once; an empty query selects everything. `matches`
/// receives the already-lowercased needle.
pub fn filter_indices<T>(
    items: &[T],
    query: &str,
    matches: impl Fn(&T, &str) -> bool,
) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..items.len()).collect();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| matches(item, &q))
        .map(|(i, _)| i)
        .collect()
}

/// Per-render prep for the virtual list: clone the filtered rows out of the
/// source snapshot, pre-compute the uniform item sizes the virtual list
/// requires, and derive the empty flag.
pub fn prepare_list_items<T: Clone>(
    source: &[T],
    filtered_indices: &[usize],
    row_height: f32,
) -> (Arc<Vec<T>>, Rc<Vec<Size<Pixels>>>, bool) {
    let filtered: Vec<T> = filtered_indices
        .iter()
        .map(|&i| source[i].clone())
        .collect();
    let item_sizes = Rc::new(
        (0..filtered.len())
            .map(|_| Size {
                width: px(0.0),
                height: px(row_height),
            })
            .collect::<Vec<_>>(),
    );
    let filtered = Arc::new(filtered);
    let is_empty = filtered.is_empty();
    (filtered, item_sizes, is_empty)
}

/// How the panel shell hosts its search input row.
pub enum SearchRow {
    /// Bare input in an `mb_1` wrapper (snippets / tunnels).
    Bare,
    /// Input inside a flex row with a trailing slot. The row chrome is
    /// rendered even when the slot is `None` (history's refresh button is
    /// only present when the active backend supports a history reload).
    WithSuffix(Option<AnyElement>),
}

/// The shared panel body: full-size column with the search row on top and,
/// below it, either the empty-state placeholder or the list itself.
///
/// The list is **not** wrapped in its own bordered card. The panel already
/// has a divider on the side facing the terminal, and the tab strip above it
/// supplies the top edge; a third nested border made the panel read as a box
/// inside a box (and cost usable width on every side). Instead the search row
/// is separated by a hairline and the rows sit directly on the panel surface,
/// the way a shadcn sidebar/list reads.
pub fn panel_shell(
    search_id: &'static str,
    search_input: Option<Entity<InputState>>,
    search_row: SearchRow,
    is_empty: bool,
    empty_icon: &'static str,
    empty_text: String,
    footer_text: Option<String>,
    list: impl IntoElement,
    scroll_handle: &VirtualListScrollHandle,
) -> Div {
    let scroll_handle = scroll_handle.clone();
    div()
        .h_full()
        .w_full()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        // Search input, separated from the list by a hairline so the two
        // regions read as one surface with a rule — not two stacked cards.
        .when_some(search_input, |el, input| {
            let field = StyledInput::new(search_id, input).xsmall().prefix(
                svg()
                    .path("icons/search.svg")
                    .size(px(12.0))
                    .text_color(rgb(text_muted())),
            );
            el.child(
                div()
                    .px_2()
                    .py_2()
                    .border_b_1()
                    .border_color(rgb(border()))
                    .child(match search_row {
                        SearchRow::Bare => field.into_any_element(),
                        SearchRow::WithSuffix(suffix) => div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(div().flex_1().min_w_0().child(field))
                            .when_some(suffix, |el, suffix| el.child(suffix))
                            .into_any_element(),
                    }),
            )
        })
        // List + scrollbar, or empty-state placeholder.
        .when_else(
            is_empty,
            |el| {
                el.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_2p5()
                        .px_4()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size_8()
                                .rounded(RADIUS_MD)
                                .bg(rgb(surface_hover()))
                                .border_1()
                                .border_color(rgb(border()))
                                .child(
                                    svg()
                                        .path(empty_icon)
                                        .size_4()
                                        .text_color(rgb(text_muted())),
                                ),
                        )
                        .child(
                            div()
                                .text_color(rgb(text_muted()))
                                .text_xs()
                                .child(empty_text),
                        ),
                )
            },
            |el| {
                el.child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .px_2()
                        .py_1p5()
                        .child(list)
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .right_0()
                                .bottom_0()
                                .w(px(12.0))
                                .child(
                                    Scrollbar::vertical(&scroll_handle)
                                        .viewport_from_layout()
                                        .mode(ScrollbarMode::Hover),
                                ),
                        ),
                )
            },
        )
        // Compact Ghostty-style status footer.
        .when_some(footer_text, |el, text| {
            el.child(
                div()
                    .h(px(24.0))
                    .flex_shrink_0()
                    .px_2p5()
                    .border_t_1()
                    .border_color(rgb(border()))
                    .bg(rgb(bg_tab_bar()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .font_family(mono_font())
                    .text_xs()
                    .text_color(rgb(text_muted()))
                    .child(text),
            )
        })
}

/// Accessor for a panel's hovered-row slot. Returning `None` skips the
/// write + repaint entirely (tunnels without an active tab).
pub type HoverSlot<V> = fn(&mut V) -> Option<&mut Option<usize>>;

/// The shared row skeleton: fixed-height, full-width flex row with the
/// standard gap / padding / rounding. Callers append panel-specific styles
/// (e.g. `.relative()`) and any pre-transition mouse handlers before
/// passing the result to [`row_hover_chrome`].
pub fn row_base(row_id: ElementId, row_height: f32) -> Stateful<Div> {
    div()
        .id(row_id)
        .h(px(row_height))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap_1p5()
        .px_2()
        .rounded(RADIUS_MD)
}

/// Wrap a row in its transition, wire hover tracking into the panel's
/// hovered-row slot, and ease the row background with the highlight state.
/// Hover drives the row background (and, where present, the hover-button
/// strip's opacity) via `transition_when_else` — not `transition_on_hover` —
/// so overlaid buttons can stay visible while the row is hovered,
/// independent of the mouse position over the buttons themselves.
///
/// Interactive handlers that the `AnimatedWrapper` does not forward (e.g.
/// `on_mouse_down`) must already be attached to `el`.
pub fn row_hover_chrome<V: 'static>(
    el: Stateful<Div>,
    transition_id: ElementId,
    is_highlighted: bool,
    entity: WeakEntity<V>,
    row_index: usize,
    hover_slot: HoverSlot<V>,
) -> AnimatedWrapper<Stateful<Div>> {
    el.with_transition(transition_id)
        .on_hover(move |hovered, _w, cx| {
            let _ = entity.update(cx, |view, cx| {
                if let Some(row) = hover_slot(view) {
                    if *hovered {
                        *row = Some(row_index);
                    } else if *row == Some(row_index) {
                        // Only clear if we still own the hover — another
                        // row may have already claimed it (prevents the
                        // bottom-to-top glitch where `false` fires after
                        // `true`).
                        *row = None;
                    }
                    cx.notify();
                }
            });
        })
        .transition_when_else(
            is_highlighted,
            duration_fast(),
            EASE_OUT,
            |el| el.bg(rgb(surface_hover())),
            |el| el.bg(rgba((surface_hover() << 8) | 0x00)),
        )
}

/// The absolutely-positioned floating action pill overlaid on a row's right
/// edge. Smoothly fades in and pops upward with `SPRING_TACTILE` when the
/// row is hovered (matching the main page cards and tunnels panel), using a
/// solid elevated surface + hairline border so buttons stay legible over long
/// command lines.
pub fn hover_button_strip(
    id: String,
    is_hovered: bool,
    buttons: impl IntoIterator<Item = AnyElement>,
) -> impl IntoElement {
    let pill_id = ElementId::Name(id.into());
    div()
        .absolute()
        .top_0()
        .right_1p5()
        .bottom_0()
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .id(pill_id.clone())
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .gap_0p5()
                .px_1()
                .py_0p5()
                .rounded(RADIUS_SM)
                .bg(rgb(surface_active()))
                .border_1()
                .border_color(rgb(border()))
                .opacity(if is_hovered { 1.0 } else { 0.0 })
                .top(if is_hovered { px(0.0) } else { px(3.0) })
                .with_transition(pill_id)
                .transition_when_else(
                    is_hovered,
                    duration_base(),
                    SPRING_TACTILE,
                    |el| el.opacity(1.0).translate_y(px(0.0)),
                    |el| el.opacity(0.0).translate_y(px(3.0)),
                )
                .children(buttons),
        )
}

#[derive(IntoElement)]
struct PanelIconButton {
    id: ElementId,
    size: f32,
    flex_shrink0: bool,
    icon_path: &'static str,
    rest_color: u32,
    hover_color: u32,
    tooltip_key: Option<&'static str>,
    tooltip: Option<Entity<TooltipController>>,
    on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
}

impl RenderOnce for PanelIconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover_key = ElementId::NamedChild(self.id.clone().into(), "__panel_btn_hov".into());
        let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx);
        let view_id = window.current_view();

        let color_key = ElementId::NamedChild(self.id.clone().into(), "__panel_btn_col".into());
        let hover_t = Presence::new(color_key, is_hovered, duration_base(), EASE_STANDARD)
            .sample(window, cx)
            .progress;

        let rest_hsla: Hsla = rgb(self.rest_color & 0x00FF_FFFF).into();
        let hover_hsla: Hsla = rgb(self.hover_color & 0x00FF_FFFF).into();
        let icon_color = lerp_hsla(rest_hsla, hover_hsla, hover_t);
        let bg_color = Hsla {
            a: 0.16 * hover_t,
            ..hover_hsla
        };

        let tooltip = self.tooltip;
        let tooltip_for_click = tooltip.clone();
        let tooltip_key = self.tooltip_key;
        let on_click = self.on_click;

        div()
            .id(self.id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(self.size))
            .when(self.flex_shrink0, |el| el.flex_shrink_0())
            .rounded(px(4.0))
            .cursor_pointer()
            .bg(bg_color)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_hover(move |hovered, w, cx| {
                hover_state.update(cx, |v, _| *v = *hovered);
                cx.notify(view_id);
                if let (Some(tc), Some(key)) = (tooltip.as_ref(), tooltip_key) {
                    if *hovered {
                        tc.update(cx, |t, cx| {
                            t.show(t!(key).to_string(), w.mouse_position(), cx);
                        });
                    } else {
                        tc.update(cx, |t, cx| {
                            t.hide(cx);
                        });
                    }
                }
            })
            .on_click(move |e, w, cx| {
                cx.stop_propagation();
                if let Some(ref tc) = tooltip_for_click {
                    tc.update(cx, |t, cx| t.dismiss(cx));
                }
                (on_click)(e, w, cx)
            })
            .child(svg().path(self.icon_path).size(px(13.0)).text_color(icon_color))
    }
}

/// The ghost icon button used in panel rows and toolbars: smoothly eases its
/// icon & subtle pill background toward `hover_color` on hover, with a
/// tooltip and a click action.
pub fn panel_icon_button(
    id: String,
    size: f32,
    flex_shrink0: bool,
    icon_path: &'static str,
    tooltip_key: &'static str,
    tooltip: Option<Entity<TooltipController>>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    panel_icon_button_tinted(
        id,
        size,
        flex_shrink0,
        icon_path,
        text_primary(),
        tooltip_key,
        tooltip,
        on_click,
    )
}

/// Like [`panel_icon_button`], but eases the icon and background pill toward
/// an explicit accent `hover_color` on hover (e.g. green for Run, cyan for
/// Paste, blue for Save).
#[allow(clippy::too_many_arguments)]
pub fn panel_icon_button_tinted(
    id: String,
    size: f32,
    flex_shrink0: bool,
    icon_path: &'static str,
    hover_color: u32,
    tooltip_key: &'static str,
    tooltip: Option<Entity<TooltipController>>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    panel_icon_button_colors(
        id,
        size,
        flex_shrink0,
        icon_path,
        text_muted(),
        hover_color,
        Some(tooltip_key),
        tooltip,
        on_click,
    )
}

/// Full-control variant of [`panel_icon_button`] allowing a custom resting
/// icon color (e.g. green for a running tunnel stop icon, yellow for a
/// favorited star) and optional tooltip while keeping the exact same hover
/// color easing and translucent pill style across every panel.
#[allow(clippy::too_many_arguments)]
pub fn panel_icon_button_colors(
    id: String,
    size: f32,
    flex_shrink0: bool,
    icon_path: &'static str,
    rest_color: u32,
    hover_color: u32,
    tooltip_key: Option<&'static str>,
    tooltip: Option<Entity<TooltipController>>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    PanelIconButton {
        id: ElementId::Name(id.into()),
        size,
        flex_shrink0,
        icon_path,
        rest_color,
        hover_color,
        tooltip_key,
        tooltip,
        on_click: Box::new(on_click),
    }
}

// ---------------------------------------------------------------------------
// Spinning refresh button (continuous spin while refreshing + C1-continuous
// ease-out to the next full 360° rest position when done)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum SpinPhase {
    Idle,
    Spinning {
        started_at: Instant,
        anchor_turns: f32,
        speed_tps: f32,
    },
    Finishing {
        started_at: Instant,
        start_turns: f32,
        target_turns: f32,
        duration_secs: f32,
        from_rest: bool,
    },
}

#[derive(Clone, Copy, Debug)]
struct RefreshSpinState {
    last_nonce: u64,
    phase: SpinPhase,
}

impl Default for RefreshSpinState {
    fn default() -> Self {
        Self {
            last_nonce: 0,
            phase: SpinPhase::Idle,
        }
    }
}

#[inline]
fn ease_in_out_cubic(u: f32) -> f32 {
    if u < 0.5 {
        4.0 * u * u * u
    } else {
        1.0 - (-2.0 * u + 2.0).powi(3) / 2.0
    }
}

#[inline]
fn spin_period_secs() -> f32 {
    let base_ms = duration_base().as_secs_f32() * 1000.0;
    if base_ms <= 0.0 {
        return 0.0;
    }
    (0.65 * (base_ms / 150.0)).clamp(0.25, 1.5)
}

impl RefreshSpinState {
    fn sample_turns(&mut self, now: Instant) -> f32 {
        match self.phase {
            SpinPhase::Idle => 0.0,
            SpinPhase::Spinning {
                started_at,
                anchor_turns,
                speed_tps,
            } => anchor_turns + now.saturating_duration_since(started_at).as_secs_f32() * speed_tps,
            SpinPhase::Finishing {
                started_at,
                start_turns,
                target_turns,
                duration_secs,
                from_rest,
            } => {
                let elapsed = now.saturating_duration_since(started_at).as_secs_f32();
                let u = if duration_secs <= 0.0 {
                    1.0
                } else {
                    (elapsed / duration_secs).clamp(0.0, 1.0)
                };
                if u >= 1.0 {
                    self.phase = SpinPhase::Idle;
                    0.0
                } else {
                    let eased = if from_rest {
                        ease_in_out_cubic(u)
                    } else {
                        1.0 - (1.0 - u) * (1.0 - u)
                    };
                    start_turns + (target_turns - start_turns) * eased
                }
            }
        }
    }

    /// Advance the spin state machine for the current frame.
    ///
    /// Returns `(angle_radians, needs_next_frame)`.
    fn step(
        &mut self,
        now: Instant,
        spinning: bool,
        trigger_nonce: u64,
        period_secs: f32,
    ) -> (f32, bool) {
        let triggered = trigger_nonce != self.last_nonce;
        self.last_nonce = trigger_nonce;

        if period_secs <= 0.0 {
            self.phase = SpinPhase::Idle;
            return (0.0, false);
        }

        let speed_tps = 1.0 / period_secs;
        let cur_turns = self.sample_turns(now);

        if spinning {
            if !matches!(self.phase, SpinPhase::Spinning { .. }) {
                self.phase = SpinPhase::Spinning {
                    started_at: now,
                    anchor_turns: cur_turns,
                    speed_tps,
                };
            }
        } else if matches!(self.phase, SpinPhase::Spinning { .. }) {
            // Smoothly decelerate to the next full turn (360° rest alignment)
            // with C1 velocity continuity: d/dt [rem * (1 - (1 - t/D)^2)]|_{t=0}
            // = 2 * rem / D == speed_tps  =>  D = 2 * rem / speed_tps.
            let target = if cur_turns < 0.05 {
                1.0
            } else {
                let c = cur_turns.ceil();
                if (c - cur_turns) < 1e-4 { cur_turns } else { c }
            };
            let rem = (target - cur_turns).max(0.0);
            if rem < 1e-4 {
                self.phase = SpinPhase::Idle;
            } else {
                let duration_secs = (2.0 * rem / speed_tps).max(0.08);
                self.phase = SpinPhase::Finishing {
                    started_at: now,
                    start_turns: cur_turns,
                    target_turns: target,
                    duration_secs,
                    from_rest: false,
                };
            }
        } else if triggered {
            // Instant/synchronous refresh pulse (e.g. local directory reload):
            // complete a full smooth rotation to the next whole turn.
            match self.phase {
                SpinPhase::Idle => {
                    self.phase = SpinPhase::Finishing {
                        started_at: now,
                        start_turns: 0.0,
                        target_turns: 1.0,
                        duration_secs: (period_secs * 0.85).max(0.25),
                        from_rest: true,
                    };
                }
                SpinPhase::Finishing { .. } => {
                    let mut target = cur_turns.ceil();
                    if (target - cur_turns) < 0.25 {
                        target += 1.0;
                    }
                    let rem = (target - cur_turns).max(0.25);
                    self.phase = SpinPhase::Finishing {
                        started_at: now,
                        start_turns: cur_turns,
                        target_turns: target,
                        duration_secs: (2.0 * rem / speed_tps).max(0.2),
                        from_rest: false,
                    };
                }
                SpinPhase::Spinning { .. } => {}
            }
        }

        let final_turns = self.sample_turns(now);
        match self.phase {
            SpinPhase::Idle => (0.0, false),
            SpinPhase::Spinning { .. } | SpinPhase::Finishing { .. } => {
                (final_turns.rem_euclid(1.0) * TAU, true)
            }
        }
    }
}

#[derive(IntoElement)]
struct PanelRefreshButton {
    id: ElementId,
    size: f32,
    flex_shrink0: bool,
    spinning: bool,
    trigger_nonce: u64,
    tooltip_key: Option<&'static str>,
    tooltip: Option<Entity<TooltipController>>,
    on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
}

impl RenderOnce for PanelRefreshButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover_key = ElementId::NamedChild(self.id.clone().into(), "__panel_btn_hov".into());
        let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx);
        let view_id = window.current_view();

        let color_key = ElementId::NamedChild(self.id.clone().into(), "__panel_btn_col".into());
        let hover_t = Presence::new(color_key, is_hovered, duration_base(), EASE_STANDARD)
            .sample(window, cx)
            .progress;

        let spin_key = ElementId::NamedChild(self.id.clone().into(), "__panel_btn_spin".into());
        let initial_nonce = self.trigger_nonce;
        let spin_state = window.use_keyed_state(spin_key, cx, move |_, _| RefreshSpinState {
            last_nonce: initial_nonce,
            phase: SpinPhase::Idle,
        });
        let now = Instant::now();
        let period = spin_period_secs();
        let (angle, animating) = spin_state.update(cx, |state, _| {
            state.step(now, self.spinning, self.trigger_nonce, period)
        });
        if animating {
            window.request_animation_frame();
        }

        let rest_hsla: Hsla = rgb(text_muted() & 0x00FF_FFFF).into();
        let hover_hsla: Hsla = rgb(text_primary() & 0x00FF_FFFF).into();
        let icon_t = if self.spinning { 1.0 } else { hover_t };
        let icon_color = lerp_hsla(rest_hsla, hover_hsla, icon_t);
        let bg_color = Hsla {
            a: 0.16 * hover_t,
            ..hover_hsla
        };

        let tooltip = self.tooltip;
        let tooltip_for_click = tooltip.clone();
        let tooltip_key = self.tooltip_key;
        let on_click = self.on_click;

        let mut icon = svg()
            .path("icons/refresh-cw.svg")
            .size(px(13.0))
            .text_color(icon_color);
        if animating && angle > 0.0 {
            icon = icon.with_transformation(Transformation::rotate(radians(angle)));
        }

        div()
            .id(self.id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(self.size))
            .when(self.flex_shrink0, |el| el.flex_shrink_0())
            .rounded(px(4.0))
            .cursor_pointer()
            .bg(bg_color)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_hover(move |hovered, w, cx| {
                hover_state.update(cx, |v, _| *v = *hovered);
                cx.notify(view_id);
                if let (Some(tc), Some(key)) = (tooltip.as_ref(), tooltip_key) {
                    if *hovered {
                        tc.update(cx, |t, cx| {
                            t.show(t!(key).to_string(), w.mouse_position(), cx);
                        });
                    } else {
                        tc.update(cx, |t, cx| {
                            t.hide(cx);
                        });
                    }
                }
            })
            .on_click(move |e, w, cx| {
                cx.stop_propagation();
                if let Some(ref tc) = tooltip_for_click {
                    tc.update(cx, |t, cx| t.dismiss(cx));
                }
                (on_click)(e, w, cx)
            })
            .child(icon)
    }
}

/// Ghost refresh icon button that spins continuously while `spinning` is
/// `true` and decelerates smoothly to the next full 360° rest alignment once
/// refreshing finishes. Incrementing `trigger_nonce` also triggers a smooth
/// single-turn pulse for synchronous refreshes (e.g. local filesystem reload).
#[allow(clippy::too_many_arguments)]
pub fn panel_refresh_button(
    id: String,
    size: f32,
    flex_shrink0: bool,
    spinning: bool,
    trigger_nonce: u64,
    tooltip_key: &'static str,
    tooltip: Option<Entity<TooltipController>>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    PanelRefreshButton {
        id: ElementId::Name(id.into()),
        size,
        flex_shrink0,
        spinning,
        trigger_nonce,
        tooltip_key: Some(tooltip_key),
        tooltip,
        on_click: Box::new(on_click),
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::time::{Duration, Instant};

    use super::{RefreshSpinState, SpinPhase};

    #[test]
    fn spinning_finishes_at_next_whole_turn() {
        let t0 = Instant::now();
        let mut s = RefreshSpinState::default();
        let period = 0.5; // 2 turns/sec

        // Start spinning.
        let (a0, active0) = s.step(t0, true, 1, period);
        assert!(active0);
        assert!(a0.abs() < 1e-4);

        // After 0.625s -> 1.25 turns (quarter past 1 full turn).
        let t1 = t0 + Duration::from_millis(625);
        let (a1, active1) = s.step(t1, true, 1, period);
        assert!(active1);
        assert!((a1 - 0.25 * TAU).abs() < 1e-3);

        // Refresh completes at t1: should decelerate smoothly to target = 2.0 turns.
        // Remaining = 0.75 turns; D = 2 * 0.75 / 2.0 = 0.75s.
        let (_a2, active2) = s.step(t1, false, 1, period);
        assert!(active2);
        match s.phase {
            SpinPhase::Finishing { target_turns, .. } => {
                assert!((target_turns - 2.0).abs() < 1e-4);
            }
            other => panic!("expected Finishing, got {other:?}"),
        }

        // Halfway through deceleration (t1 + 0.375s): still active and past 1.25 turns.
        let t_mid = t1 + Duration::from_millis(375);
        let (a_mid, active_mid) = s.step(t_mid, false, 1, period);
        assert!(active_mid);
        assert!(a_mid > 0.25 * TAU);

        // Once deceleration finishes (t1 + 0.8s): settled cleanly back to Idle (0 rad).
        let t_done = t1 + Duration::from_millis(800);
        let (a_done, active_done) = s.step(t_done, false, 1, period);
        assert!(!active_done);
        assert!(a_done.abs() < 1e-4);
        assert!(matches!(s.phase, SpinPhase::Idle));
    }

    #[test]
    fn sync_pulse_completes_one_full_turn() {
        let t0 = Instant::now();
        let mut s = RefreshSpinState::default();
        let period = 0.6;

        // Trigger nonce increments while spinning=false (local sync refresh).
        let (_a0, active0) = s.step(t0, false, 1, period);
        assert!(active0);
        match s.phase {
            SpinPhase::Finishing {
                start_turns,
                target_turns,
                from_rest,
                ..
            } => {
                assert!(from_rest);
                assert!(start_turns.abs() < 1e-4);
                assert!((target_turns - 1.0).abs() < 1e-4);
            }
            other => panic!("expected Finishing pulse, got {other:?}"),
        }

        // Mid-turn: near 180 deg.
        let t_mid = t0 + Duration::from_millis(255);
        let (a_mid, active_mid) = s.step(t_mid, false, 1, period);
        assert!(active_mid);
        assert!(a_mid > 0.3 * TAU && a_mid < 0.7 * TAU);

        // After completion: back to Idle at 0 rad.
        let t_done = t0 + Duration::from_millis(600);
        let (a_done, active_done) = s.step(t_done, false, 1, period);
        assert!(!active_done);
        assert!(a_done.abs() < 1e-4);
    }
}
