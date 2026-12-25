use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crate::color::*;
use crate::components::tabs::{TabPane, Tabs};
use crate::motion::{
    EASE_FLUID, SPRING_SMOOTH, content_follow, duration_drawer, duration_instant,
};
use crate::views::panel::PanelKind;
use crate::views::panel::ai::AiPanel;
use crate::views::panel::history_command_panel::HistoryCommandPanel;
use crate::views::panel::sftp::SftpPanel;
use crate::views::panel::snippets_panel::SnippetsPanel;

/// Default panel width for a fresh install / reset.
pub const PANEL_WIDTH: f32 = 220.0;
/// Minimum draggable panel width — keeps the panel usable.
pub const MIN_PANEL_WIDTH: f32 = 280.0;
/// Maximum draggable panel width — prevents the panel from swallowing
/// the terminal area on very wide windows.
pub const MAX_PANEL_WIDTH: f32 = 900.0;

/// Half-width of the grabbable band around the panel divider, in px.
pub const PANEL_DIVIDER_HIT: f32 = 3.0;

/// Effective maximum panel width for the given window width: the smaller
/// of [`MAX_PANEL_WIDTH`] and 2/3 of the window width.
pub fn effective_max_panel_width(window_width: f32) -> f32 {
    MAX_PANEL_WIDTH
        .min(window_width * 3.0 / 5.0)
        .max(MIN_PANEL_WIDTH)
}

/// State held while dragging the panel resize divider.
#[derive(Clone, Copy, Debug)]
pub struct PanelDrag {
    /// Panel width at drag start, in px.
    pub start_width: f32,
    /// Cursor x at drag start, in window px.
    pub start_x: f32,
    /// Current live panel width, in px (updated each mouse-move).
    pub width: f32,
}

/// Right-hand panel capability set for the active terminal backend. Each
/// flag maps to a `CrabPortTerminal` capability method; the panel renders
/// only the panes whose flag is `true`, so a Telnet tab shows History +
/// Snippets (no SFTP / Tunnels) while an SSH tab shows all four.
pub struct PanelCaps {
    pub sftp: bool,
    pub history: bool,
    pub snippets: bool,
    pub tunnels: bool,
    /// AI assistant pane — endpoint-scoped (driven by `config.ai.enabled`),
    /// not backend-scoped.
    pub ai: bool,
}

pub fn render_panel(
    show: bool,
    active_kind: PanelKind,
    caps: PanelCaps,
    sftp_panel: Entity<SftpPanel>,
    snippets_panel: Entity<SnippetsPanel>,
    history_panel: Entity<HistoryCommandPanel>,
    tunnels_panel: Entity<crate::views::panel::tunnels_panel::TunnelsPanel>,
    // The active terminal pane's AI panel. `None` on tabs without a terminal
    // session (the Home page): panels are per terminal, so there is nothing
    // to show. Callers pass `caps.ai` already gated on this being `Some`.
    ai_panel: Option<Entity<AiPanel>>,
    on_change: Option<std::rc::Rc<dyn Fn(usize, &mut Window, &mut App) + 'static>>,
    // Current panel width in px (live drag value or persisted config value).
    width: f32,
    // Whether a drag is in progress. When true the width is applied
    // instantly without the show/hide transition so the panel tracks
    // the cursor with zero latency.
    dragging: bool,
) -> impl IntoElement {
    // Fixed pane order so the positional index is stable for a given
    // capability set. SFTP is first (only on SSH), then History, Snippets,
    // Tunnels (only on SSH), and AI last (any terminal tab while enabled).
    let any_visible = caps.sftp || caps.history || caps.snippets || caps.tunnels || caps.ai;
    let visible = show && any_visible;

    // Derive the positional index the active `PanelKind` maps to in the
    // filtered pane list. Falls back to 0 (first visible pane) when the
    // stored kind isn't available for this backend — e.g. switching from
    // an SSH tab (Tunnels selected) to a Telnet tab.
    let mut kinds: Vec<PanelKind> = Vec::with_capacity(5);
    if caps.sftp {
        kinds.push(PanelKind::Sftp);
    }
    if caps.history {
        kinds.push(PanelKind::History);
    }
    if caps.snippets {
        kinds.push(PanelKind::Snippets);
    }
    if caps.tunnels {
        kinds.push(PanelKind::Tunnels);
    }
    if caps.ai {
        kinds.push(PanelKind::Ai);
    }
    let active_idx = kinds
        .iter()
        .position(|k| *k == active_kind)
        .unwrap_or(0)
        .min(kinds.len().saturating_sub(1));

    // The inner content is always rendered so the width transition has
    // something to reveal/crop. When `visible` is false the outer div
    // animates to w_0 and `overflow_hidden` clips the content away —
    // giving a smooth shrink instead of the content vanishing instantly.
    //
    // `flex_shrink_0` is essential: this panel sits in a `flex_row` next to
    // the terminal view (which requests `size_full` = 100% width). Without
    // it, flex would shrink the panel below its target 220px, but the inner
    // div is pinned to `w(PANEL_WIDTH)` so the scrollbar would render at
    // 220px and get clipped by the shrunk outer box — making the scrollbar
    // invisible.
    // The Tabs element ID encodes the capability signature so that
    // switching between backends with different pane counts (SSH = 4 panes
    // vs Telnet/local = 2 panes) gets a fresh set of gpui-animation
    // transition IDs. Without this, the track / panel transition state
    // cached for the old pane count persists and drives the layout to a
    // wrong position (e.g. track stuck at left(-3) from a 4-pane render
    // while only 2 panes exist), causing the panel to render clipped /
    // half-width.
    // Capability signature: keys both the Tabs element and the content's
    // follow transition, so switching between backends with different pane
    // counts starts from a fresh state instead of inheriting the old pane
    // set's transition / fade pose.
    let caps_sig = format!(
        "{}{}{}{}{}",
        caps.sftp as u8, caps.history as u8, caps.snippets as u8, caps.tunnels as u8, caps.ai as u8
    );
    let tabs_id = SharedString::from(format!("panel-tabs-{caps_sig}"));
    let mut tabs = Tabs::new(tabs_id)
        .gap_0()
        .ctrl_style(|s| {
            s.rounded_none()
                .bg(rgb(bg_tab_bar()))
                .border_b_1()
                .border_color(rgb(border()))
                .px_2()
                .py_1()
        })
        .active(active_idx)
        .when_some(on_change, |tabs, cb| {
            tabs.on_change(move |idx, w, cx| cb(idx, w, cx))
        });
    // Add panes in the same fixed order as `kinds` above so the positional
    // index stays consistent.
    if caps.sftp {
        tabs = tabs.pane(TabPane::new("", sftp_panel).icon("icons/folder.svg"));
    }
    if caps.history {
        tabs = tabs.pane(TabPane::new("", history_panel).icon("icons/clock.svg"));
    }
    if caps.snippets {
        tabs = tabs.pane(TabPane::new("", snippets_panel).icon("icons/braces.svg"));
    }
    if caps.tunnels {
        tabs = tabs.pane(TabPane::new("", tunnels_panel).icon("icons/waypoints.svg"));
    }
    if caps.ai {
        if let Some(ai_panel) = ai_panel {
            tabs = tabs.pane(TabPane::new("", ai_panel).icon("icons/sparkles.svg"));
        }
    }

    // Always use the same `with_transition` element so the animation
    // engine keeps a consistent identity across drag / non-drag frames.
    // During a drag we snap instantly (`duration_instant()` + `EASE_FLUID`)
    // so the divider tracks the cursor with zero latency; otherwise the
    // velvety critically-damped `SPRING_SMOOTH` glides the drawer open/closed
    // and preserves physical momentum on mid-flight reversals.
    div()
        .id("panel-sidebar")
        .h_full()
        .overflow_hidden()
        .flex_shrink_0()
        .w_0()
        .with_transition("panel-sidebar-width")
        .when_else(
            dragging,
            |el| {
                el.transition_when_else(
                    visible,
                    duration_instant(),
                    EASE_FLUID,
                    move |el| el.w(px(width)),
                    |el| el.w_0(),
                )
            },
            |el| {
                el.transition_when_else(
                    visible,
                    duration_drawer(),
                    SPRING_SMOOTH,
                    move |el| el.w(px(width)),
                    |el| el.w_0(),
                )
            },
        )
        .child(
            div()
                .h_full()
                .w(px(width))
                .border_l_1()
                .border_color(rgb(border()))
                .bg(sidebar_bg_color())
                // The pane content yields on its own behind the drawer frame:
                // it fades and glides subtly (`10px`) from the right edge so
                // the reveal feels weightless and coordinated instead of
                // popping in behind a moving clip edge.
                .child(content_follow(
                    ElementId::Name(format!("panel-content-{caps_sig}").into()),
                    visible,
                    px(10.0),
                    div().h_full().w_full(),
                    tabs.h_full(),
                )),
        )
        .into_any_element()
}

/// Clamp a live drag width to the legal panel range for this window.
fn clamp_drag_width(width: f32, window: &Window) -> f32 {
    let eff_max = effective_max_panel_width(f32::from(window.viewport_size().width));
    width.clamp(MIN_PANEL_WIDTH, eff_max)
}

/// The resize divider handle between terminal and panel: a narrow strip
/// with negative margins so it overlaps the panel border while remaining
/// grabbable. Mouse-down starts a [`PanelDrag`] on the app.
pub fn render_panel_divider(
    handle: &Entity<crate::app::CrabportApp>,
    panel_width: f32,
) -> impl IntoElement {
    let handle = handle.clone();
    div()
        .id("panel-resize-handle")
        .flex_shrink_0()
        .h_full()
        .w(px(PANEL_DIVIDER_HIT * 2.0))
        .ml(px(-PANEL_DIVIDER_HIT))
        .mr(px(-PANEL_DIVIDER_HIT))
        .cursor_col_resize()
        .occlude()
        .on_mouse_down(MouseButton::Left, {
            move |event, _window, cx| {
                handle.update(cx, |app, cx| {
                    app.panel_drag = Some(PanelDrag {
                        start_width: panel_width,
                        start_x: f32::from(event.position.x),
                        width: panel_width,
                    });
                    cx.notify();
                });
            }
        })
}

/// Transparent zero-size canvas whose paint callback registers
/// window-level mouse listeners for the panel resize drag.
/// `window.on_mouse_event` can only be called during paint, so this
/// canvas hooks into the paint phase. The listeners are registered every
/// frame but no-op when `panel_drag` is `None`.
pub fn render_panel_drag_canvas(handle: &Entity<crate::app::CrabportApp>) -> impl IntoElement {
    let handle_for_canvas = handle.clone();
    canvas(
        |_bounds, _window, _cx| {},
        move |_bounds, _state, window, _cx| {
            let handle_for_move = handle_for_canvas.clone();
            window.on_mouse_event({
                let handle = handle_for_move.clone();
                move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let _ = handle.update(cx, |app, cx| {
                        if let Some(ref mut drag) = app.panel_drag {
                            let delta = drag.start_x - f32::from(event.position.x);
                            let new_width = clamp_drag_width(drag.start_width + delta, window);
                            if (new_width - drag.width).abs() > 0.01 {
                                drag.width = new_width;
                                cx.notify();
                            }
                        }
                    });
                }
            });
            window.on_mouse_event({
                let handle = handle_for_move.clone();
                move |_event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let _ = handle.update(cx, |app, cx| {
                        if let Some(drag) = app.panel_drag.take() {
                            let clamped = clamp_drag_width(drag.width, window);
                            let _ = crabport_core::config::update(|cfg| {
                                cfg.appearance.panel_width = clamped;
                            });
                            cx.notify();
                        }
                    });
                }
            });
        },
    )
    .w_0()
    .h_0()
}
