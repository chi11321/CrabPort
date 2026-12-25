//! Shared builders for the full-page sidebar list views (sessions /
//! snippets / tunnels): row containers with hover easing, favorite stars,
//! and animated group-collapse bodies.
//!
//! All three grouped views render the exact same chrome; only the row
//! *content* and the mouse handlers differ, so those come in as closures
//! while the ids, spacing, and transitions live here once.

use std::rc::Rc;

use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::color::*;
use crate::motion::{EASE_STANDARD, RADIUS_LG, RADIUS_MD, SPRING_TACTILE, duration_fast};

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

/// Termius-style elevated card container for the responsive Sessions /
/// Tunnels / Snippets grid. Rests on `surface_hover()` with a 1px hairline
/// border, lifting to `surface_active()` + brighter border on hover / context
/// menu focus.
pub fn interactive_card<V: 'static>(
    card_id: ElementId,
    width: Pixels,
    is_highlighted: bool,
    entity: WeakEntity<V>,
    key: (i64, bool),
    hover_slot: fn(&mut V) -> &mut Option<(i64, bool)>,
    decorate: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    children: Vec<AnyElement>,
) -> impl IntoElement {
    let base = div()
        .id(card_id.clone())
        .relative()
        .w(width)
        .flex()
        .flex_col()
        .gap_2p5()
        .p_3()
        .rounded(RADIUS_LG)
        .bg(rgb(surface_hover()))
        .border_1()
        .border_color(rgb(border()))
        .cursor_pointer();
    decorate(base)
        .with_transition(card_id)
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
            SPRING_TACTILE,
            |el| {
                el.bg(rgb(surface_active()))
                    .border_color(rgb(input_border_hover()))
                    .translate_y(px(-2.0))
            },
            |el| {
                el.bg(rgb(surface_hover()))
                    .border_color(rgb(border()))
                    .translate_y(px(0.0))
            },
        )
        .children(children)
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

/// Favorite star toggle at the far right of a row. Fades in on hover;
/// stays visible (yellow) when already favorited so the user can see +
/// unstar.
pub fn favorite_star(
    id_prefix: &str,
    item_id: i64,
    is_favorite: bool,
    visible: bool,
    on_toggle: impl Fn(&mut App) + 'static,
) -> impl IntoElement {
    let star_id = ElementId::Name(format!("{}-star-{}", id_prefix, item_id).into());
    div()
        .id(star_id.clone())
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path("icons/star.svg")
                .size_4()
                .text_color(rgb(if is_favorite {
                    term_yellow()
                } else {
                    text_muted()
                })),
        )
        .with_transition(star_id)
        .transition_when_else(
            visible,
            duration_fast(),
            EASE_STANDARD,
            |el| el.opacity(1.0),
            |el| el.opacity(0.0),
        )
        .on_click(move |_e, _w, cx| {
            on_toggle(cx);
        })
}

/// Collapsible group body rendered as a responsive multi-column Termius card
/// grid. Toggles crisply without fixed-height clipping so wrapped rows flow
/// naturally at any window width.
pub fn collapsible_group_body(
    id_prefix: &str,
    group_id: i64,
    expanded: bool,
    _row_count: usize,
    _row_height: f32,
    rows: Vec<AnyElement>,
) -> AnyElement {
    let body_id = ElementId::Name(format!("{}-group-body-{}", id_prefix, group_id).into());
    if !expanded {
        return div().id(body_id).into_any_element();
    }
    div()
        .id(body_id)
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_3()
        .pt_1()
        .pb_2()
        .children(rows)
        .into_any_element()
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
