//! SFTP-tab-specific toolbar pieces.
//!
//! The SFTP tab shares the generic toolbar framework with the terminal
//! tab (see `crabport-ui/src/layouts/toolbar.rs` and
//! `crabport-ui/src/views/terminal/toolbar.rs`). The terminal toolbar
//! owns the "metrics + SFTP progress" slots; this module owns the
//! SFTP-tab-only actions that don't fit the slot model — currently just
//! the transfer-panel toggle button, which opens the global
//! [`TransferCenter`] (live jobs with pause / cancel, plus recent history).

use crabport_core::t;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::preset::pop::PopOriginExt;

use crate::color::*;
use crate::components::tooltip::TooltipController;
use crate::layouts::toolbar::color_accent;
use crate::motion::{EASE_STANDARD, RADIUS_SM, duration_fast};
use crate::views::sftp::TransferCenter;

// ---------------------------------------------------------------------------
// render_transfers_toggle
// ---------------------------------------------------------------------------

/// Render the transfer-panel toggle button shown in the bottom toolbar (both
/// on the SFTP tab and on SFTP-capable terminal tabs).
///
/// Uses the Lucide `arrow-up-down` icon (upload/download transfers) and acts
/// as the `preset::pop` launch origin for the [`TransferCenter`] popover so
/// the panel springs open directly out of this button and folds back into it
/// on close. When transfers are active, the icon subtly tints to the accent
/// color without attaching a numeric badge.
pub fn render_transfers_toggle(
    controller: Entity<TransferCenter>,
    on: bool,
    has_active: bool,
    tooltip_ctrl: Entity<TooltipController>,
) -> impl IntoElement {
    let btn_id = ElementId::Name("sftp-transfers-toggle".into());

    let hover_bg = rgba((surface_hover() << 8) | 0xFF);
    let active_bg = rgba((surface_active() << 8) | 0xCC);
    let rest_bg = if on {
        active_bg
    } else {
        rgba((surface_hover() << 8) | 0x00)
    };
    let accent = color_accent();
    let tooltip_text = t!("sftp.transfers_title").to_string();
    let tooltip_for_click = tooltip_ctrl.clone();

    div()
        .id(btn_id.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded(RADIUS_SM)
        .cursor_pointer()
        .bg(rest_bg)
        .pop_origin("sftp-transfer-panel")
        .with_transition(btn_id)
        .on_hover(move |hovered, w, cx| {
            if *hovered {
                tooltip_ctrl.update(cx, |t, cx| {
                    t.show(tooltip_text.clone(), w.mouse_position(), cx);
                });
            } else {
                tooltip_ctrl.update(cx, |t, cx| t.hide(cx));
            }
        })
        .on_click(move |e, _w, cx| {
            tooltip_for_click.update(cx, |t, cx| t.dismiss(cx));
            // Toggle the popover, anchoring it to the click position.
            controller.update(cx, |c, cx| {
                c.toggle(e.position(), cx);
            });
            cx.stop_propagation();
        })
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rest_bg)
            }
        })
        .child(
            svg()
                .path("icons/arrow-up-down.svg")
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(rgb(if has_active {
                    accent
                } else if on {
                    text_primary()
                } else {
                    text_muted()
                })),
        )
}
