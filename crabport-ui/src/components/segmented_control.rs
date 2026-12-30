use crate::color::*;
use crate::motion::{
    EASE_STANDARD, RADIUS_MD, RADIUS_SM, SPRING_TACTILE, duration_base, duration_fast,
    duration_slower,
};
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::lerp_hsla;
use gpui_animation::presence::Presence;
use std::rc::Rc;

pub struct Segment {
    pub label: AnyElement,
    /// Optional icon path (e.g. `"icons/folder.svg"`). When set, the
    /// SegmentedControl renders an `svg` alongside `label` and drives its
    /// `text_color` transition itself — GPUI's `svg` element does NOT
    /// inherit `text_color` from the parent div, so a svg passed via
    /// `label` alone can't animate color with the tab's active/hover
    /// state. Keeping the icon as a first-class field lets the control
    /// attach its own transition to the svg.
    pub icon: Option<SharedString>,
    pub on_select: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
}

impl Segment {
    /// `label` accepts any element. Pass a `&str` / `SharedString` for a
    /// plain text tab, or an `svg()` / `div()` for a composite tab.
    ///
    /// For an icon-only tab whose color animates with active/hover state,
    /// prefer `.new("", ...).icon("icons/folder.svg")` — see `icon`.
    pub fn new(label: impl IntoElement + 'static) -> Self {
        Self {
            label: label.into_any_element(),
            icon: None,
            on_select: None,
        }
    }

    /// Attach an icon to this segment. The svg's `text_color` is driven by
    /// the SegmentedControl (animated between `text_primary()` when active /
    /// hovered and `text_muted()` otherwise), so pass an empty label if you
    /// want an icon-only tab.
    pub fn icon(mut self, path: impl Into<SharedString>) -> Self {
        self.icon = Some(path.into());
        self
    }

    pub fn on_select(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(f));
        self
    }
}

#[derive(IntoElement)]
pub struct SegmentedControl {
    id: ElementId,
    style: StyleRefinement,
    segments: Vec<Segment>,
    active: usize,
    tab_height: Option<Pixels>,
    compact: bool,
}

impl Styled for SegmentedControl {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl SegmentedControl {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            style: Default::default(),
            segments: Vec::new(),
            active: 0,
            tab_height: None,
            compact: false,
        }
    }

    /// Set a custom inner height for the segment tabs (and sliding indicator).
    pub fn tab_height(mut self, height: Pixels) -> Self {
        self.tab_height = Some(height);
        self
    }

    /// Render denser typography, icon sizing, and horizontal padding for
    /// compact popovers and inline toolbars.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn segment(mut self, seg: Segment) -> Self {
        self.segments.push(seg);
        self
    }

    pub fn active(mut self, index: usize) -> Self {
        self.active = index;
        self
    }

    /// Clean up all gpui-animation state associated with this SegmentedControl.
    /// Call this when the component is removed from the render tree.
    pub fn cleanup_animation(id: &ElementId, segment_count: usize) {
        let spacer_id: ElementId = ElementId::Name(format!("{}-spacer", id).into());
        gpui_animation::reset_transition(&spacer_id);
        for i in 0..segment_count {
            let tab_id: ElementId = ElementId::Name(format!("{}-tab-{}", id, i).into());
            gpui_animation::reset_transition(&tab_id);
        }
    }
}

impl RenderOnce for SegmentedControl {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let count = self.segments.len().max(1);
        let active = self.active.min(count - 1);

        // Each segment occupies an equal fraction of the total width.
        let seg_width = 1.0_f32 / count as f32;

        // ---------------------------------------------------------------------------
        // Sliding indicator
        //
        // Layout: an absolute track layer fills the inner container. Inside it, a
        // spacer div is animated to width = active * seg_width, pushing the
        // indicator body to the correct position. This avoids percentage `left` on
        // absolute children, which would be sized against the wrong ancestor.
        // ---------------------------------------------------------------------------
        let spacer_id: ElementId = ElementId::Name(format!("{}-spacer", self.id).into());

        let mut spacer = div()
            .id(spacer_id.clone())
            .flex_none()
            .h_full()
            .w(DefiniteLength::Fraction(0.0))
            .with_transition(spacer_id);

        // Register one transition_when_else per segment. The last rule whose
        // condition is true wins. transition_when_else (vs transition_when) gives
        // the library explicit knowledge of both branches, which is required for
        // correct interpolation in both the forward and reverse directions.
        for i in 0..count {
            let target = DefiniteLength::Fraction(i as f32 * seg_width);
            spacer = spacer.transition_when_else(
                active == i,
                duration_slower(),
                SPRING_TACTILE,
                move |state| state.w(target),
                |state| state,
            );
        }

        let indicator_id: ElementId = ElementId::Name(format!("{}-indicator", self.id).into());

        // The indicator body is exactly one segment wide. flex_none prevents it
        // from participating in flex growth/shrink. h_full fills the track height.
        let indicator = div()
            .id(indicator_id)
            .flex_none()
            .w(DefiniteLength::Fraction(seg_width))
            .h_full()
            .rounded(RADIUS_SM)
            .bg(rgb(bg_base()));

        // The track is absolute and fills the inner container via inset_0.
        // Children use h_full to match the track height explicitly.
        let track = div()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .child(spacer)
            .child(indicator);

        // ---------------------------------------------------------------------------
        // Per-tab hover backdrop (underneath `track`) + foreground labels (above)
        //
        // Separating the hover pill into a dedicated layer *below* `track`
        // guarantees two things:
        // 1. The active sliding indicator (`bg_base`) is NEVER covered or
        //    muddied by a hover wash — even while sliding across a hovered tab.
        // 2. Hovering an inactive tab smoothly eases a crisp `surface_active`
        //    pill (clearly visible over both `surface_hover` and `bg_tab_bar`)
        //    while driving both label and icon color via independent `Presence`
        //    curves so clicking a hovered tab never stalls or drops animation.
        // ---------------------------------------------------------------------------
        let view_id = window.current_view();
        let active_hsla: Hsla = rgb(text_primary() & 0x00FF_FFFF).into();
        let inactive_hsla: Hsla = rgb(text_muted() & 0x00FF_FFFF).into();
        let hover_fill_hsla: Hsla = rgb(surface_active() & 0x00FF_FFFF).into();

        let mut hover_cells: Vec<AnyElement> = Vec::with_capacity(count);
        let mut tabs: Vec<AnyElement> = Vec::with_capacity(count);

        for (i, seg) in self.segments.into_iter().enumerate() {
            let is_active = i == active;
            let on_select = seg.on_select;
            let tab_id: ElementId = ElementId::Name(format!("{}-tab-{}", self.id, i).into());

            let hover_key = ElementId::NamedChild(tab_id.clone().into(), "__seg_hovered".into());
            let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
            let is_hovered = *hover_state.read(cx);

            let hover_t = Presence::new(
                ElementId::NamedChild(tab_id.clone().into(), "__seg_hover_bg".into()),
                is_hovered && !is_active,
                duration_fast(),
                EASE_STANDARD,
            )
            .sample(window, cx)
            .progress;

            let emphasis_t = Presence::new(
                ElementId::NamedChild(tab_id.clone().into(), "__seg_fg".into()),
                is_active || is_hovered,
                duration_base(),
                EASE_STANDARD,
            )
            .sample(window, cx)
            .progress;

            let fg = lerp_hsla(inactive_hsla, active_hsla, emphasis_t);
            let hover_bg = Hsla {
                a: 0.9 * hover_t,
                ..hover_fill_hsla
            };

            hover_cells.push(
                div()
                    .flex_none()
                    .w(DefiniteLength::Fraction(seg_width))
                    .h_full()
                    .rounded(RADIUS_SM)
                    .bg(hover_bg)
                    .into_any_element(),
            );

            let mut tab = div()
                .id(tab_id)
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(RADIUS_SM)
                .text_color(fg)
                .cursor_pointer()
                .on_hover(move |hovered, _w, cx| {
                    let changed = hover_state.update(cx, |v, _| {
                        if *v != *hovered {
                            *v = *hovered;
                            true
                        } else {
                            false
                        }
                    });
                    if changed {
                        cx.notify(view_id);
                    }
                });

            if self.compact {
                tab = tab.gap_1().px_2().text_size(px(11.0));
            } else {
                tab = tab.gap_1p5().px_3().text_sm();
            }
            if self.tab_height.is_some() {
                tab = tab.h_full();
            } else if !self.compact {
                tab = tab.py_1();
            } else {
                tab = tab.py_0p5();
            }

            if let Some(path) = seg.icon {
                let icon_size = if self.compact { px(11.5) } else { px(16.0) };
                tab = tab.child(
                    svg()
                        .path(path)
                        .size(icon_size)
                        .flex_shrink_0()
                        .text_color(fg),
                );
            }

            tab = tab.child(seg.label);

            if let Some(cb) = on_select {
                tabs.push(
                    tab.on_click(move |_e, w, cx| {
                        cb(w, cx);
                    })
                    .into_any_element(),
                );
            } else {
                tabs.push(tab.into_any_element());
            }
        }

        let hover_track = div()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .children(hover_cells);

        // ---------------------------------------------------------------------------
        // Root
        // ---------------------------------------------------------------------------
        // inner is `relative` so the absolute track layers position themselves
        // against it rather than a higher ancestor.
        let mut inner = div()
            .relative()
            .flex()
            .flex_row()
            .w_full()
            .child(hover_track)
            .child(track)
            .children(tabs);
        if let Some(h) = self.tab_height {
            inner = inner.h(h);
        }

        let mut root = div()
            .id(self.id)
            // Softer than `surface_active`: the strip is chrome, not a control
            // the user presses. The sliding `bg_base` indicator supplies the
            // contrast for the selected tab.
            .bg(rgb(surface_hover()))
            .rounded(RADIUS_MD)
            .p_0p5()
            .child(inner);

        root.style().refine(&self.style);
        root
    }
}
