//! Unified scrollbar overlay and frame-rate-independent smooth scrolling.
//!
//! Replaces scattered direct `gpui_component::scroll::Scrollbar`,
//! `.overflow_y_scrollbar()`, and bare `.overflow_y_scroll()` call sites with
//! two consistent primitives:
//!
//! - [`ScrollView`]: a complete vertical scroll container with an optional
//!   external [`ScrollHandle`], consistent overlay scrollbar, and smooth
//!   mouse-wheel scrolling.
//! - [`ScrollbarOverlay`]: a consistent overlay scrollbar + optional smooth
//!   mouse-wheel driver for containers that manage their own scrollable element
//!   (such as `v_virtual_list`, `gpui::list`, or the terminal grid).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::FluentBuilder;
use gpui::*;
pub use gpui_component::scroll::{ScrollbarHandle, ScrollbarMode};
use gpui_component::scroll::Scrollbar;

use crate::motion::duration_base;

/// Unified overlay width for vertical scrollbars across the entire app.
pub const SCROLLBAR_WIDTH: f32 = 14.0;

/// Baseline exponential decay rate (1/s) for smooth wheel scrolling at 1.0×
/// animation speed. Half-life ≈ 38 ms; reaches 95% of target in ≈ 165 ms.
const BASE_SMOOTH_LAMBDA: f32 = 18.0;

/// Snap threshold in logical pixels: once within this distance of the target
/// offset we settle cleanly and stop requesting animation frames.
const SETTLE_EPSILON_PX: f32 = 0.35;

/// Drift threshold in logical pixels used to detect external scroll changes
/// (e.g. dragging the scrollbar thumb or programmatic `scroll_to_item`).
const EXTERNAL_DRIFT_PX: f32 = 1.5;

/// Compute the live exponential decay rate scaled by the user's global
/// animation speed setting. Returns `None` when animations are disabled.
#[inline]
fn smooth_lambda() -> Option<f32> {
    let base_ms = duration_base().as_secs_f32() * 1000.0;
    if base_ms <= 0.0 {
        return None;
    }
    let scale = (150.0 / base_ms).clamp(0.5, 2.0);
    Some(BASE_SMOOTH_LAMBDA * scale)
}

// ---------------------------------------------------------------------------
// SmoothScrollState — frame-rate-independent exponential-decay wheel smoother
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub(crate) struct SmoothScrollState {
    active: bool,
    target_y: f32,
    last_applied_y: f32,
    last_frame: Option<Instant>,
}

impl SmoothScrollState {
    /// Accumulate a discrete vertical wheel delta (`delta_y`, negative = scroll
    /// down) against the current offset `cur_y` (`<= 0`) and maximum scrollable
    /// extent `max_y` (`>= 0`).
    ///
    /// Returns `true` if the event should be consumed (`stop_propagation`) and
    /// animated; returns `false` if the container cannot scroll further in that
    /// direction so the wheel event can bubble to an outer scroll container.
    pub(crate) fn push_wheel_delta(
        &mut self,
        now: Instant,
        cur_y: f32,
        max_y: f32,
        delta_y: f32,
    ) -> bool {
        if max_y <= 0.5 || delta_y.abs() < 0.01 {
            return false;
        }
        // If an external scroll (thumb drag / jump) happened since our last
        // animated frame, re-anchor from the live offset.
        if !self.active || (cur_y - self.last_applied_y).abs() > EXTERNAL_DRIFT_PX {
            self.target_y = cur_y;
            self.last_applied_y = cur_y;
        }

        let next_target = (self.target_y + delta_y).clamp(-max_y, 0.0);
        // Already at the boundary and wheel pushes further past it → let parent
        // scroll containers handle the event.
        if (next_target - self.target_y).abs() < 0.01 && (next_target - cur_y).abs() < 0.5 {
            return false;
        }

        self.target_y = next_target;
        self.active = true;
        if self.last_frame.is_none() {
            self.last_frame = Some(now);
        }
        true
    }

    /// Advance one animation frame.
    ///
    /// Returns `Some((next_y, still_animating))` when the handle's Y offset
    /// should be updated, or `None` when idle or cancelled by an external
    /// scroll (such as dragging the scrollbar thumb).
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        cur_y: f32,
        max_y: f32,
        lambda: f32,
    ) -> Option<(f32, bool)> {
        if !self.active {
            return None;
        }

        // Detect external offset changes (thumb drag, keyboard jump, layout
        // reset) and yield immediately so we never fight the user.
        if (cur_y - self.last_applied_y).abs() > EXTERNAL_DRIFT_PX {
            self.active = false;
            self.last_frame = None;
            return None;
        }

        self.target_y = self.target_y.clamp(-max_y.max(0.0), 0.0);
        let dt = self
            .last_frame
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
            .clamp(0.001, 0.05);
        self.last_frame = Some(now);

        let diff = self.target_y - cur_y;
        if diff.abs() <= SETTLE_EPSILON_PX {
            let final_y = self.target_y;
            self.active = false;
            self.last_frame = None;
            self.last_applied_y = final_y;
            return Some((final_y, false));
        }

        let alpha = 1.0 - (-lambda * dt).exp();
        let next_y = (cur_y + diff * alpha).clamp(-max_y.max(0.0), 0.0);
        self.last_applied_y = next_y;
        Some((next_y, true))
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }
}

/// Compute the maximum vertical scrollable distance (`>= 0`) for any
/// [`ScrollbarHandle`].
#[inline]
fn max_vertical_scroll<H: ScrollbarHandle>(handle: &H) -> f32 {
    let content_h: f32 = handle.content_size().height.into();
    let viewport_h: f32 = handle.viewport_bounds().size.height.into();
    (content_h - viewport_h).max(0.0)
}

/// Drive one frame of smooth scrolling against `handle`, requesting the next
/// animation frame while still settling.
fn drive_smooth_frame<H: ScrollbarHandle>(
    handle: &H,
    state: &Rc<RefCell<SmoothScrollState>>,
    window: &mut Window,
) {
    let Some(lambda) = smooth_lambda() else {
        state.borrow_mut().active = false;
        return;
    };
    let offset = handle.offset();
    let cur_y: f32 = offset.y.into();
    let max_y = max_vertical_scroll(handle);
    let step = state
        .borrow_mut()
        .tick(Instant::now(), cur_y, max_y, lambda);
    if let Some((next_y, still_animating)) = step {
        handle.set_offset(point(offset.x, px(next_y)));
        if still_animating {
            window.request_animation_frame();
        }
    }
}

/// Shared wheel-event handler for discrete mouse wheels. Returns `true` when
/// the event was consumed for smooth scrolling.
fn handle_smooth_wheel<H: ScrollbarHandle>(
    event: &ScrollEvent,
    handle: &H,
    state: &Rc<RefCell<SmoothScrollState>>,
    view_id: EntityId,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    // High-precision trackpad / touch gestures already provide native 1:1
    // inertia; never intercept them.
    if event.delta.precise() {
        return false;
    }
    if smooth_lambda().is_none() {
        return false;
    }

    let line_height = window.line_height();
    let delta = event.delta.pixel_delta(line_height);
    let delta_y: f32 = delta.y.into();
    let cur_y: f32 = handle.offset().y.into();
    let max_y = max_vertical_scroll(handle);

    let consumed = state
        .borrow_mut()
        .push_wheel_delta(Instant::now(), cur_y, max_y, delta_y);
    if consumed {
        cx.stop_propagation();
        cx.notify(view_id);
    }
    consumed
}

// ---------------------------------------------------------------------------
// ScrollbarOverlay — unified overlay scrollbar (+ optional smooth wheel driver)
// ---------------------------------------------------------------------------

/// Unified vertical scrollbar overlay that can be dropped as a sibling inside
/// any `relative()` scroll container (virtual lists, `gpui::list`, terminal
/// view, etc.).
///
/// By default it uses [`ScrollbarMode::Hover`] and attaches a smooth
/// mouse-wheel interceptor for discrete wheels. Call `.smooth(false)` for
/// surfaces that manage their own wheel events (such as the terminal).
#[derive(IntoElement)]
pub struct ScrollbarOverlay<H: ScrollbarHandle + Clone> {
    id: ElementId,
    handle: H,
    mode: ScrollbarMode,
    smooth: bool,
}

impl<H: ScrollbarHandle + Clone> ScrollbarOverlay<H> {
    pub fn vertical(id: impl Into<ElementId>, handle: H) -> Self {
        Self {
            id: id.into(),
            handle,
            mode: ScrollbarMode::Hover,
            smooth: true,
        }
    }

    pub fn mode(mut self, mode: ScrollbarMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn smooth(mut self, smooth: bool) -> Self {
        self.smooth = smooth;
        self
    }
}

impl<H: ScrollbarHandle + Clone> RenderOnce for ScrollbarOverlay<H> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = self.handle;
        let mode = self.mode;
        let smooth = self.smooth;

        let smooth_state = if smooth {
            let state_key = ElementId::NamedChild(self.id.clone().into(), "__smooth_scroll".into());
            let cell = window.use_keyed_state(state_key, cx, |_, _| {
                Rc::new(RefCell::new(SmoothScrollState::default()))
            });
            let state = cell.read(cx).clone();
            drive_smooth_frame(&handle, &state, window);
            Some(state)
        } else {
            None
        };

        let view_id = window.current_view();

        div()
            .id(self.id)
            .absolute()
            .inset_0()
            // Invisible full-area wheel capture canvas for virtual-list /
            // external-handle scroll containers. Uses `HitboxBehavior::Normal`
            // so it never blocks clicks, hovers, or drags underneath, while
            // `hitbox.should_handle_scroll(window)` respects occluding modals
            // and context menus above it.
            .when_some(smooth_state, |el, state| {
                let handle = handle.clone();
                el.child(
                    canvas(
                        move |bounds, window, _cx| {
                            window.insert_hitbox(bounds, HitboxBehavior::Normal)
                        },
                        move |_bounds, hitbox, window, _cx| {
                            let handle = handle.clone();
                            let state = state.clone();
                            window.on_mouse_event(
                                move |event: &ScrollEvent, phase, window, cx| {
                                    if phase != DispatchPhase::Capture
                                        || !hitbox.should_handle_scroll(window)
                                    {
                                        return;
                                    }
                                    handle_smooth_wheel(event, &handle, &state, view_id, window, cx);
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            // Right-edge scrollbar track + thumb.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(SCROLLBAR_WIDTH))
                    .child(
                        Scrollbar::vertical(&handle)
                            .viewport_from_layout()
                            .mode(mode),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------
// ScrollView — complete unified vertical scroll container
// ---------------------------------------------------------------------------

/// Unified vertical scroll container with smooth wheel scrolling and a
/// consistent right-edge [`Scrollbar`] overlay.
///
/// Styles applied directly to `ScrollView` (e.g. `.flex_1().min_h_0().max_h(...)`)
/// refine the outer viewport wrapper. Padding intended to inset the scrolled
/// content should either be set via `.content_style(...)` or on the child
/// element so the scrollbar track always stays flush with the viewport edges.
#[derive(IntoElement)]
pub struct ScrollView {
    id: ElementId,
    style: StyleRefinement,
    content_style: StyleRefinement,
    handle: Option<ScrollHandle>,
    mode: ScrollbarMode,
    smooth: bool,
    children: Vec<AnyElement>,
}

impl ScrollView {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            style: StyleRefinement::default(),
            content_style: StyleRefinement::default(),
            handle: None,
            mode: ScrollbarMode::Hover,
            smooth: true,
            children: Vec::new(),
        }
    }

    /// Supply an external [`ScrollHandle`] when the caller needs programmatic
    /// scroll control (e.g. resetting or reading offset). Otherwise a keyed
    /// handle is managed automatically.
    pub fn handle(mut self, handle: ScrollHandle) -> Self {
        self.handle = Some(handle);
        self
    }

    /// Set the scrollbar visibility mode (defaults to [`ScrollbarMode::Hover`]).
    pub fn mode(mut self, mode: ScrollbarMode) -> Self {
        self.mode = mode;
        self
    }

    /// Enable or disable smooth mouse-wheel scrolling (enabled by default).
    pub fn smooth(mut self, smooth: bool) -> Self {
        self.smooth = smooth;
        self
    }

    /// Customize the inner content wrapper (e.g. padding, flex layout, gap)
    /// while keeping the scrollbar track aligned to the outer viewport bounds.
    pub fn content_style(mut self, f: impl FnOnce(Div) -> Div) -> Self {
        let mut d = div();
        d.style().refine(&self.content_style);
        let mut d = f(d);
        self.content_style = d.style().clone();
        self
    }
}

impl Styled for ScrollView {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl ParentElement for ScrollView {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for ScrollView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = match self.handle {
            Some(h) => h,
            None => {
                let handle_key =
                    ElementId::NamedChild(self.id.clone().into(), "__scroll_handle".into());
                window
                    .use_keyed_state(handle_key, cx, |_, _| ScrollHandle::default())
                    .read(cx)
                    .clone()
            }
        };

        let smooth_state = if self.smooth {
            let state_key = ElementId::NamedChild(self.id.clone().into(), "__smooth_scroll".into());
            let cell = window.use_keyed_state(state_key, cx, |_, _| {
                Rc::new(RefCell::new(SmoothScrollState::default()))
            });
            let state = cell.read(cx).clone();
            drive_smooth_frame(&handle, &state, window);
            Some(state)
        } else {
            None
        };

        let view_id = window.current_view();
        let area_id = ElementId::NamedChild(self.id.clone().into(), "__scroll_area".into());
        let content_id = ElementId::NamedChild(self.id.clone().into(), "__scroll_content".into());

        // Inner content wrapper: receives `on_scroll` in Bubble phase *before*
        // the outer `overflow_y_scroll()` div, so nested scrollables (like a
        // multi-line textarea inside a form) still get first dibs on wheel
        // events while outer discrete wheel events are smoothly animated.
        let mut inner = div().id(content_id).w_full().min_h_full().flex_none();
        inner.style().refine(&self.content_style);
        let inner = inner
            .when_some(smooth_state, |el, state| {
                let handle = handle.clone();
                el.on_scroll(move |event, window, cx| {
                    handle_smooth_wheel(event, &handle, &state, view_id, window, cx);
                })
            })
            .children(self.children);

        let mut outer = div()
            .id(self.id)
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden();
        outer.style().refine(&self.style);

        outer
            .child(
                div()
                    .id(area_id)
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(inner),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(SCROLLBAR_WIDTH))
                    .child(
                        Scrollbar::vertical(&handle)
                            .viewport_from_layout()
                            .mode(self.mode),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{BASE_SMOOTH_LAMBDA, SmoothScrollState};

    #[test]
    fn smooth_scroll_accumulates_and_settles_at_target() {
        let t0 = Instant::now();
        let mut s = SmoothScrollState::default();

        // Scroll down by 90px in a 1000px scrollable range.
        assert!(s.push_wheel_delta(t0, 0.0, 1000.0, -90.0));
        assert!(s.is_active());

        // Step several 16ms frames and verify monotonic approach to -90.0.
        let mut cur = 0.0;
        let mut t = t0;
        let mut still = true;
        for _ in 0..40 {
            t += Duration::from_millis(16);
            if let Some((next, active)) = s.tick(t, cur, 1000.0, BASE_SMOOTH_LAMBDA) {
                assert!(next <= cur, "expected downward motion: {next} vs {cur}");
                assert!(next >= -90.0);
                cur = next;
                still = active;
                if !active {
                    break;
                }
            }
        }
        assert!(!still, "should settle within 40 frames");
        assert!((cur - -90.0).abs() < 1e-3);
    }

    #[test]
    fn external_thumb_drag_cancels_smooth_animation() {
        let t0 = Instant::now();
        let mut s = SmoothScrollState::default();
        assert!(s.push_wheel_delta(t0, 0.0, 1000.0, -120.0));

        // First frame moves partway down.
        let t1 = t0 + Duration::from_millis(16);
        let (y1, active) = s.tick(t1, 0.0, 1000.0, BASE_SMOOTH_LAMBDA).unwrap();
        assert!(active && y1 < 0.0);

        // User drags thumb to -500.0 -> smoother yields immediately.
        let t2 = t1 + Duration::from_millis(16);
        assert!(s.tick(t2, -500.0, 1000.0, BASE_SMOOTH_LAMBDA).is_none());
        assert!(!s.is_active());
    }

    #[test]
    fn boundary_wheel_does_not_consume_event() {
        let t0 = Instant::now();
        let mut s = SmoothScrollState::default();

        // Already at top (0.0), scrolling further up (+60.0) should bubble.
        assert!(!s.push_wheel_delta(t0, 0.0, 500.0, 60.0));
        // Already at bottom (-500.0), scrolling further down (-60.0) should bubble.
        assert!(!s.push_wheel_delta(t0, -500.0, 500.0, -60.0));
        // Non-scrollable container (max_y == 0) should bubble.
        assert!(!s.push_wheel_delta(t0, 0.0, 0.0, -60.0));
    }
}
