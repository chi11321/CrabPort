//! SFTP-tab-specific toolbar pieces.
//!
//! The SFTP tab shares the generic toolbar framework with the terminal
//! tab (see `crabport-ui/src/layouts/toolbar.rs` and
//! `crabport-ui/src/views/terminal/toolbar.rs`). The terminal toolbar
//! owns the "metrics + SFTP progress" slots; this module owns the
//! SFTP-tab-only actions that don't fit the slot model — currently just
//! the transfer-panel toggle button, which opens the global
//! [`TransferCenter`] (live jobs with pause / cancel, plus recent history).

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::preset::pop::PopOriginExt;

use crate::color::*;
use crate::components::list_row::mono_font;
use crate::layouts::toolbar::color_accent;
use crate::motion::{EASE_STANDARD, RADIUS_SM, duration_fast};
use crate::views::sftp::TransferCenter;

// ---------------------------------------------------------------------------
// render_transfers_toggle
// ---------------------------------------------------------------------------

/// Render the transfer-panel toggle button shown in the bottom toolbar.
///
/// Uses the Lucide `arrow-up-down` icon (upload/download transfers) and acts
/// as the `preset::pop` launch origin for the [`TransferCenter`] popover so
/// the panel springs open directly out of this button and folds back into it
/// on close. When `active_count > 0`, displays a compact accent badge beside
/// the icon so in-flight transfers are visible at a glance.
pub fn render_transfers_toggle(
    controller: Entity<TransferCenter>,
    on: bool,
    active_count: usize,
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

    div()
        .id(btn_id.clone())
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap_1()
        .h(px(22.0))
        .min_w(px(22.0))
        .px(px(if active_count > 0 { 5.0 } else { 0.0 }))
        .rounded(RADIUS_SM)
        .cursor_pointer()
        .bg(rest_bg)
        .pop_origin("sftp-transfer-panel")
        .with_transition(btn_id)
        .on_click(move |e, _w, cx| {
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
                .text_color(rgb(if active_count > 0 {
                    accent
                } else if on {
                    text_primary()
                } else {
                    text_muted()
                })),
        )
        .when(active_count > 0, |el| {
            el.child(
                div()
                    .font_family(mono_font())
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(accent))
                    .child(active_count.to_string()),
            )
        })
}
