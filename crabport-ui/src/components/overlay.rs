//! Shared overlay rendering helpers.
//!
//! Several dialogs and forms (alert, group form, connection form, snippet
//! form, tunnel form) render a near-identical dimmed backdrop overlay with
//! an animated fade-in/out. [`render_overlay`] encapsulates that pattern so
//! each call site passes just its id, open flag, on-close callback, and
//! dialog content.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::motion::{EASE_LINEAR, duration_base};

thread_local! {
    static LAST_PAGE_BOUNDS: Cell<Option<Bounds<Pixels>>> = const { Cell::new(None) };
}

/// Record the active collection page's window-space bounds during prepaint so
/// [`render_pop_overlay`] already has exact container coordinates on the very
/// first frame a form mounts (zero sidebar/tabbar offset glitch).
pub fn record_page_bounds(bounds: Bounds<Pixels>) {
    LAST_PAGE_BOUNDS.with(|cell| cell.set(Some(bounds)));
}

/// Layered architectural glow & elevation shadow stack shared by floating
/// modals (connection/tunnel/snippet/group forms, alert dialogs, command
/// palette, host selector).
///
/// Combines:
/// 1. Deep grounding drop shadow to separate the modal from the dimmed backdrop.
/// 2. Restrained, desaturated ambient halo derived from `accent` (never neon).
/// 3. Subtle 1px inset top-edge studio sheen.
///
/// Pair with `gpui-animation 0.3.1` (`shadow(modal_glow_shadows(...))` vs
/// `shadow(vec![])`) so the halo smoothly blooms in on open and dissolves on close.
pub fn modal_glow_shadows(accent: u32) -> Vec<BoxShadow> {
    let raw: Hsla = rgb(accent & 0x00FF_FFFF).into();
    let soft_halo = Hsla {
        s: (raw.s * 0.42).min(0.40),
        l: raw.l.clamp(0.52, 0.66),
        a: 0.22,
        ..raw
    };
    vec![
        BoxShadow {
            color: rgba(0x00000099).into(),
            offset: point(px(0.0), px(20.0)),
            blur_radius: px(48.0),
            spread_radius: px(-8.0),
            inset: false,
        },
        BoxShadow {
            color: soft_halo,
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(36.0),
            spread_radius: px(-2.0),
            inset: false,
        },
        BoxShadow {
            color: Hsla {
                h: 0.0,
                s: 0.0,
                l: 1.0,
                a: 0.07,
            },
            offset: point(px(0.0), px(1.0)),
            blur_radius: px(0.0),
            spread_radius: px(0.0),
            inset: true,
        },
    ]
}

/// Light click-away overlay for origin-anchored pop modals (Edit / New forms).
///
/// Unlike [`render_overlay`] (which always dims the full screen heavily and
/// centers its child), this layer keeps the background airy (`#00000028` so
/// surrounding cards remain legible), tracks its own exact window-space
/// [`Bounds<Pixels>`], and hands those bounds to `build_child` so
/// `gpui_animation::preset::pop::PopTransitionExt::with_pop_origin_in` can place and
/// grow the modal right out of the clicked button with zero coordinate drift.
pub fn render_pop_overlay<E: IntoElement>(
    overlay_id: impl Into<ElementId>,
    open: bool,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    window: &mut Window,
    cx: &mut App,
    build_child: impl FnOnce(Bounds<Pixels>, &App) -> E,
) -> impl IntoElement {
    let overlay_id = overlay_id.into();
    let bounds_key = ElementId::NamedChild(overlay_id.clone().into(), "__pop_bounds".into());
    let fallback_bounds = LAST_PAGE_BOUNDS
        .with(Cell::get)
        .unwrap_or_else(|| Bounds::new(point(px(0.0), px(0.0)), window.viewport_size()));
    let bounds_state = window.use_keyed_state(bounds_key, cx, |_, _| fallback_bounds);
    let container_bounds = *bounds_state.read(cx);

    let bounds_for_prepaint = bounds_state.clone();
    let bounds_probe = canvas(
        move |bounds, _window, cx| {
            bounds_for_prepaint.update(cx, |slot, _| {
                *slot = bounds;
            });
        },
        |_bounds, (), _window, _cx| {},
    )
    .absolute()
    .inset_0();

    let child = build_child(container_bounds, cx);

    div()
        .id(overlay_id.clone())
        .absolute()
        .size_full()
        .top_0()
        .left_0()
        .bg(rgba(0x00000000))
        .when(open, |el| {
            el.occlude().on_click(move |_e, w, cx| {
                if let Some(ref cb) = on_close {
                    cb(w, cx);
                }
            })
        })
        .with_transition(overlay_id)
        .transition_when_else(
            open,
            duration_base(),
            EASE_LINEAR,
            |el| el.bg(rgba(0x0000002E)),
            |el| el.bg(rgba(0x00000000)),
        )
        .child(bounds_probe)
        .child(child)
}

/// Render a full-screen dimmed overlay that fades in/out when `open`
/// toggles. The overlay occludes + captures clicks while open (so a
/// backdrop click fires `on_close`) and does nothing while hidden so it
/// doesn't block interaction.
///
/// `overlay_id` must be unique per dialog instance — each caller uses a
/// fixed name (e.g. `"conn-form-overlay"`, `"alert-overlay"`).
pub fn render_overlay(
    overlay_id: impl Into<ElementId>,
    open: bool,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    child: impl IntoElement,
) -> impl IntoElement {
    let overlay_id = overlay_id.into();
    div()
        .id(overlay_id.clone())
        .absolute()
        .size_full()
        .top_0()
        .left_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000000))
        .when(open, |el| {
            el.occlude().on_click(move |_e, w, cx| {
                if let Some(ref cb) = on_close {
                    cb(w, cx);
                }
            })
        })
        .with_transition(overlay_id)
        .transition_when_else(
            open,
            duration_base(),
            EASE_LINEAR,
            |el| el.bg(rgba(0x00000080)),
            |el| el.bg(rgba(0x00000000)),
        )
        .child(child)
}
