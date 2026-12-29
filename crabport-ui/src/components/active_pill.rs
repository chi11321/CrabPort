//! Shared animated active/selected left accent pill component.
//!
//! Replaces the identical per-view left indicator pills previously duplicated
//! across the Home sidebar (`ActiveNavPill`), SFTP file rows
//! (`AnimatedSelectionBar`), and the toolbar disk-usage popover
//! (`ActiveDiskPill`).

use gpui::*;
use gpui_animation::presence::Presence;

use crate::color::term_blue;
use crate::motion::{SPRING_TACTILE, duration_moderate};

/// How the pill sizes itself vertically inside its parent row.
#[derive(Clone, Copy)]
enum PillGeometry {
    /// Fixed resting height centered within a known row height (`top = (row_h - h) / 2`).
    Centered { height: f32, row_height: f32 },
    /// Expands vertically from `hidden_inset` toward `active_inset` on top & bottom.
    Inset { hidden_inset: f32, active_inset: f32 },
}

/// Reusable spring-animated vertical accent pill pinned to the left edge of a
/// selectable/active row.
///
/// Renders `.absolute().size_0()` when unmounted so it never shifts sibling
/// flex children horizontally on enter/exit.
#[derive(IntoElement)]
pub struct ActivePill {
    id: ElementId,
    active: bool,
    geometry: PillGeometry,
    color: Option<u32>,
}

impl ActivePill {
    /// Create a pill centered inside a row of `row_height` px, expanding from
    /// `2 px` to `height` px on activation.
    pub fn centered(id: impl Into<ElementId>, active: bool, height: f32, row_height: f32) -> Self {
        Self {
            id: id.into(),
            active,
            geometry: PillGeometry::Centered { height, row_height },
            color: None,
        }
    }

    /// Create a pill defined by top/bottom inset (expands from `hidden_inset`
    /// inward to `active_inset` on activation — ideal for variable-height rows).
    pub fn inset(
        id: impl Into<ElementId>,
        active: bool,
        hidden_inset: f32,
        active_inset: f32,
    ) -> Self {
        Self {
            id: id.into(),
            active,
            geometry: PillGeometry::Inset {
                hidden_inset,
                active_inset,
            },
            color: None,
        }
    }

    /// Override the accent color (defaults to live `term_blue()`).
    #[allow(dead_code)]
    pub fn color(mut self, color: u32) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for ActivePill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sample = Presence::new(self.id, self.active, duration_moderate(), SPRING_TACTILE)
            .sample(window, cx);
        if !sample.is_mounted() {
            return div().absolute().size_0().into_any_element();
        }
        let p = sample.progress;
        let fill = rgb(self.color.unwrap_or_else(term_blue));

        match self.geometry {
            PillGeometry::Centered { height, row_height } => {
                let h = (height * p).max(2.0);
                div()
                    .absolute()
                    .left(px(1.0))
                    .top(px((row_height - h) * 0.5))
                    .w(px(3.0))
                    .h(px(h))
                    .rounded_full()
                    .bg(fill)
                    .opacity(p)
                    .into_any_element()
            }
            PillGeometry::Inset {
                hidden_inset,
                active_inset,
            } => {
                let inset = hidden_inset + (active_inset - hidden_inset) * p;
                div()
                    .absolute()
                    .top(px(inset))
                    .bottom(px(inset))
                    .left(px(1.0))
                    .w(px(3.0))
                    .rounded_full()
                    .bg(fill)
                    .opacity(p)
                    .into_any_element()
            }
        }
    }
}
