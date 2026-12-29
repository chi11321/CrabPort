//! Connection-history page — the full-page sidebar view listing past
//! connection events (one row per attempt, most-recent-first).
//!
//! Listed when the sidebar's "History" item is active. Mirrors
//! [`crate::views::snippets::SnippetsView`]: an `Entity` view held in
//! `AppCtx`, refreshed via `set_state` before each render, reading its
//! rows straight from the Store's `connection_history` table. The view's
//! own state is just the hovered row (driving the hover transition).
//!
//! The list is virtualized via [`v_virtual_list`] — only the visible rows
//! are built each frame, paired with [`ScrollbarOverlay`] for a consistent
//! overlay scrollbar and smooth mouse-wheel scrolling. Each row has a fixed
//! height, so the failure message renders inline on the second line (next to
//! the target) instead of adding a third line.
//!
//! ```text
//! ┌───────────────────────────────────────────────┐
//! │ History                             [Clear]   │
//! │ ───────────────────────────────────────────── │
//! │ ● name [SSH]                        Success   │  ← right-click: Delete
//! │   user@host:22            2026-07-26 12:00:00 │
//! │ ● name [Telnet]                       Failed  │
//! │   user@host:23 · refused  2026-07-26 11:58:00 │
//! └───────────────────────────────────────────────┘
//! ```

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::transition::Transition;
use gpui_component::{VirtualListScrollHandle, v_virtual_list};
use rust_i18n::t;

use crabport_core::credential::HostKind;
use crabport_core::store::{ConnectionEvent, ConnectionStatus};

use crate::app_state::AppState;
use crate::color::*;
use crate::components::context_menu::{ContextMenuController, ContextMenuItem, ContextMenuState};
use crate::components::dialog::{AlertController, AlertSeverity, AlertState};
use crate::components::list_row::{SPRING_GROUP_POP, scaled_stagger};
use crate::components::scroll::ScrollbarOverlay;
use crate::motion::{EASE_STANDARD, RADIUS_MD, duration_fast};
use crate::views::collection::{
    HeaderButtonKind, header_action_button, render_page_header, render_page_separator,
};

/// Fixed height of one list row (incl. the 4 px gap below it). Required
/// by [`v_virtual_list`] to compute virtualized row offsets.
const ROW_HEIGHT: f32 = 60.0;

/// Absolute local time for a unix-seconds timestamp. Uses `chrono` so the
/// user's timezone + DST are respected.
fn format_time(secs: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(secs, 0) {
        chrono::LocalResult::Single(t) => t.format("%Y-%m-%d %H:%M:%S").to_string(),
        _ => "—".to_string(),
    }
}

/// Short protocol label for the kind chip.
fn kind_label(kind: HostKind) -> &'static str {
    match kind {
        HostKind::Ssh => "SSH",
        HostKind::Telnet => "Telnet",
        HostKind::Serial => "Serial",
    }
}

/// The `user@host:port` target line. Serial events carry the device path
/// in `address` and have no port/username, so the address stands alone.
fn target_line(e: &ConnectionEvent) -> String {
    if e.kind == HostKind::Serial {
        return e.address.clone();
    }
    if e.username.is_empty() {
        format!("{}:{}", e.address, e.port)
    } else {
        format!("{}@{}:{}", e.username, e.address, e.port)
    }
}

/// Connection-history management view.
pub struct HistoryView {
    /// The event row currently being hovered, if any. Drives the row's
    /// hover-background transition.
    hovered_event_id: Option<i64>,
    /// The event row that triggered the currently-open context menu.
    /// Keeps that row highlighted while the menu is open, even though the
    /// pointer has moved onto the menu (mirrors `SnippetsView`).
    context_menu_event_id: Option<i64>,
    /// Global context menu host (right-click Delete).
    context_menu: Option<Entity<ContextMenuController>>,
    /// Global alert dialog host (clear-all confirmation).
    alert_controller: Option<Entity<AlertController>>,
    /// Scroll handle shared by the virtual list and overlay scrollbar.
    scroll_handle: VirtualListScrollHandle,
}

impl HistoryView {
    pub fn new() -> Self {
        Self {
            hovered_event_id: None,
            context_menu_event_id: None,
            context_menu: None,
            alert_controller: None,
            scroll_handle: VirtualListScrollHandle::new(),
        }
    }

    /// Push the latest external state into the view before render
    /// (mirrors the other sidebar views — called from `render_content`).
    pub fn set_state(
        &mut self,
        context_menu: Entity<ContextMenuController>,
        alert_controller: Entity<AlertController>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(context_menu);
        self.alert_controller = Some(alert_controller);
        let _ = cx;
    }
}

impl Default for HistoryView {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum number of visible rows that receive incremental entrance stagger
/// (rows beyond this cap animate together with the last staggered slot).
const MAX_STAGGER_ROWS: usize = 8;
/// Per-row stagger interval (ms at 1.0× speed) for the history list entrance.
const ROW_STAGGER_MS: u64 = 18;

struct HistoryEntranceState {
    started_at: Instant,
    active: bool,
}

impl Render for HistoryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let events = AppState::connection_history(cx);
        let count = events.len();

        // Staggered spring entrance whenever the History page mounts fresh
        // (switching to the History sidebar tab). Once settled, `active` flips
        // to `false` so steady-state scrolling/hovering pays zero overhead.
        let entrance_state = window.use_keyed_state(
            ElementId::Name("connection-history-entrance".into()),
            cx,
            |_, _| HistoryEntranceState {
                started_at: Instant::now(),
                active: true,
            },
        );
        let entrance_started_at = if !entrance_state.read(cx).active {
            None
        } else {
            let max_slots = count.saturating_sub(1).min(MAX_STAGGER_ROWS) as u64;
            let tail_start_offset = scaled_stagger(max_slots * ROW_STAGGER_MS);
            entrance_state.update(cx, |s, _| {
                if SPRING_GROUP_POP.is_finished(s.started_at + tail_start_offset, Duration::ZERO) {
                    s.active = false;
                    None
                } else {
                    Some(s.started_at)
                }
            })
        };
        if entrance_started_at.is_some() {
            window.request_animation_frame();
        }

        // Clear stale hover if the event disappeared (deleted / evicted).
        if let Some(id) = self.hovered_event_id
            && !events.iter().any(|e| e.id == id)
        {
            self.hovered_event_id = None;
        }
        let hovered_event_id = self.hovered_event_id;

        // Clear the stale context-menu highlight once the menu closed.
        let menu_active = self
            .context_menu
            .as_ref()
            .map(|cm| cm.read_with(cx, |c, _| c.is_active()))
            .unwrap_or(false);
        if !menu_active {
            self.context_menu_event_id = None;
        }
        let context_menu_event_id = self.context_menu_event_id;

        // --- Clear-all button (confirmation alert, then wipe + repaint) ---
        let alert_controller = self.alert_controller.clone();
        let entity_for_clear = cx.entity().downgrade();
        let header_actions: Vec<AnyElement> = if count > 0 {
            vec![
                header_action_button(
                    "connection-history-clear-btn",
                    "icons/trash.svg",
                    t!("connection_history.clear").to_string(),
                    HeaderButtonKind::Ghost,
                    move |_e, _w, cx| {
                        let Some(ref ac) = alert_controller else {
                            return;
                        };
                        let entity = entity_for_clear.clone();
                        ac.update(cx, |c, cx| {
                            c.show(
                                AlertState {
                                    severity: AlertSeverity::Danger,
                                    title: t!("connection_history.clear_title").to_string().into(),
                                    description: Some(
                                        t!("connection_history.clear_prompt").to_string().into(),
                                    ),
                                    confirm_label: t!("connection_history.clear_confirm")
                                        .to_string()
                                        .into(),
                                    cancel_label: t!("terminal.host_key_cancel")
                                        .to_string()
                                        .into(),
                                    on_confirm: Some(Rc::new(move |_w, cx| {
                                        let _ =
                                            AppState::store(cx).lock().clear_connection_history();
                                        AppState::invalidate_connection_history(cx);
                                        let _ = entity.update(cx, |_, cx| cx.notify());
                                    })),
                                    ..AlertState::default()
                                },
                                cx,
                            );
                        });
                    },
                )
                .into_any_element(),
            ]
        } else {
            Vec::new()
        };

        let entity = cx.entity().downgrade();
        let context_menu = self.context_menu.clone();
        let scroll_handle = self.scroll_handle.clone();
        let item_sizes = Rc::new(vec![
            Size {
                width: px(0.0),
                height: px(ROW_HEIGHT),
            };
            count
        ]);

        div()
            .size_full()
            .flex()
            .flex_col()
            // --- Header: matches Sessions / Tunnels / Snippets pixel-for-pixel ---
            .child(render_page_header(
                t!("sidebar.history").to_string(),
                count,
                header_actions,
            ))
            // --- Separator ---
            .child(render_page_separator())
            // --- Event list (virtualized + unified scrollbar & smooth scroll) or empty state ---
            .child(div().relative().flex_1().min_h_0().px_6().py_4().when_else(
                count == 0,
                |el| {
                    el.flex().items_center().justify_center().child(
                        div()
                            .text_color(rgb(text_muted()))
                            .text_sm()
                            .child(t!("connection_history.empty").to_string()),
                    )
                },
                |el| {
                    // Only the visible rows are constructed each frame; the
                    // scroll offset persists across renders via `scroll_handle`.
                    el.child(
                        v_virtual_list(
                            cx.entity(),
                            "connection-history-list",
                            item_sizes,
                            move |_this, range, _window, _cx| {
                                let start_idx = range.start;
                                range
                                    .map(|i| {
                                        let entrance_p = entrance_started_at.map(|started_at| {
                                            let slot = i
                                                .saturating_sub(start_idx)
                                                .min(MAX_STAGGER_ROWS)
                                                as u64;
                                            let row_start =
                                                started_at + scaled_stagger(slot * ROW_STAGGER_MS);
                                            SPRING_GROUP_POP.run(row_start, Duration::ZERO)
                                        });
                                        history_row(
                                            &events[i],
                                            hovered_event_id == Some(events[i].id),
                                            context_menu_event_id == Some(events[i].id),
                                            entrance_p,
                                            entity.clone(),
                                            context_menu.clone(),
                                        )
                                        .into_any_element()
                                    })
                                    .collect()
                            },
                        )
                        .track_scroll(&scroll_handle),
                    )
                    .child(ScrollbarOverlay::vertical(
                        "connection-history-scrollbar",
                        scroll_handle.clone(),
                    ))
                },
            ))
    }
}

/// One fixed-height connection-event row. Hover eases the background via
/// the shared transition machinery; right-click opens a Delete menu (the
/// row stays highlighted while its menu is open via `force_highlight`).
fn history_row(
    event: &ConnectionEvent,
    is_hovered: bool,
    force_highlight: bool,
    entrance_p: Option<f32>,
    entity: WeakEntity<HistoryView>,
    context_menu: Option<Entity<ContextMenuController>>,
) -> impl IntoElement {
    let ok = event.status == ConnectionStatus::Success;
    let status_color = if ok { term_green() } else { term_red() };
    let status_label = if ok {
        t!("connection_history.status_success").to_string()
    } else {
        t!("connection_history.status_failed").to_string()
    };
    let event_id = event.id;
    let row_id = ElementId::Name(format!("connection-history-row-{event_id}").into());
    let is_highlighted = is_hovered || force_highlight;
    let entity_for_hover = entity.clone();

    // Outer wrapper owns the fixed row height + inter-row gap so the inner
    // card can simply fill it. Applies the staggered spring pop-in when
    // entering the History page.
    div()
        .h(px(ROW_HEIGHT))
        .w_full()
        .pb_1()
        .when_some(entrance_p, |el, p| {
            el.relative()
                .top(px((1.0 - p) * 12.0))
                .opacity(p.clamp(0.0, 1.0))
        })
        .child(
        div()
            .id(row_id.clone())
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .gap_0p5()
            .px_3()
            .rounded(RADIUS_MD)
            .bg(rgb(bg_base()))
            // Right-click: Delete this event. (Interactive handlers must be
            // attached before `with_transition` wraps the element.)
            .on_mouse_down(MouseButton::Right, move |mouse_event, _w, cx| {
                let Some(ref cm) = context_menu else {
                    return;
                };
                // Keep this row highlighted while its menu is open.
                let _ = entity.update(cx, |view, cx| {
                    view.context_menu_event_id = Some(event_id);
                    cx.notify();
                });
                let pos = mouse_event.position;
                let entity = entity.clone();
                cm.update(cx, |c, cx| {
                    c.show(
                        ContextMenuState {
                            position: pos,
                            items: vec![
                                ContextMenuItem::new(
                                    t!("connection_history.delete").to_string(),
                                    {
                                        move |_w, cx| {
                                            let _ = AppState::store(cx)
                                                .lock()
                                                .remove_connection_event(event_id);
                                            AppState::invalidate_connection_history(cx);
                                            let _ = entity.update(cx, |_, cx| cx.notify());
                                        }
                                    },
                                )
                                .danger(true),
                            ],
                            ..ContextMenuState::default()
                        },
                        cx,
                    );
                });
            })
            // Track hover of the whole row; the transition below eases the
            // background between the base and highlighted colors (same
            // pattern as `snippet_row`).
            .with_transition(row_id)
            .on_hover(move |hovered, _w, cx| {
                let _ = entity_for_hover.update(cx, |view, cx| {
                    if *hovered {
                        view.hovered_event_id = Some(event_id);
                    } else if view.hovered_event_id == Some(event_id) {
                        view.hovered_event_id = None;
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
            // Line 1: status dot + name + kind chip … status label.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(8.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(rgb(status_color)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(text_primary()))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .min_w_0()
                            .child(event.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .px_1p5()
                            .rounded(px(4.0))
                            .bg(rgb(surface_active()))
                            .text_color(rgb(text_muted()))
                            .flex_shrink_0()
                            .child(kind_label(event.kind)),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(status_color))
                            .flex_shrink_0()
                            .child(status_label),
                    ),
            )
            // Line 2: target (+ inline error when failed) … timestamp.
            // Indented by dot width + gap so it aligns with the name.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .pl(px(16.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .whitespace_nowrap()
                            .flex_shrink_0()
                            .child(target_line(event)),
                    )
                    .when_some(event.error.clone(), |el, err| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(rgb(term_red()))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .min_w_0()
                                .child(err),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .flex_shrink_0()
                            .child(format_time(event.created_at)),
                    ),
            ),
    )
}
