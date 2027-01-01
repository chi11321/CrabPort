//! Reusable directional slide + opacity transition wrapper for tab content areas.
//!
//! Used by:
//! - Main window top-level tab content area (horizontal directional glide)
//! - Main window Home sidebar pages (vertical directional glide)
//! - Auxiliary sub-window tab content panes (Settings, About, Theme Editor)
//!
//! At rest (once settled), renders zero transform/opacity overrides and schedules
//! zero animation frames.

use std::time::{Duration, Instant};

use gpui::*;
use gpui_animation::MotionScalar;

use crate::motion::Spring;

/// Critically-damped iOS-style page spring (`response ≈ 0.34 s`, `ζ ≈ 0.98`):
/// crisp launch with zero bounce and a smooth, controlled deceleration tail.
const SPRING_PAGE_GLIDE: Spring = Spring::new(340.0, 36.0);

/// Slide axis for [`TabContentTransition`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabSlideAxis {
    /// Horizontal glide (for top tab bars): moving to a higher index glides
    /// in from the right (`+dx -> 0`); lower index glides in from the left.
    Horizontal,
    /// Vertical glide (for left sidebars): moving to a higher index glides
    /// in from below (`+dy -> 0`); lower index glides in from above.
    Vertical,
}

/// Pure state machine driving [`TabContentTransition`].
pub(crate) struct TabTransitionState {
    initialized: bool,
    last_key: u64,
    last_order: isize,
    direction: f32,
    track: MotionScalar,
}

impl Default for TabTransitionState {
    fn default() -> Self {
        Self {
            initialized: false,
            last_key: 0,
            last_order: 0,
            direction: 1.0,
            track: MotionScalar::scalar(1.0),
        }
    }
}

impl TabTransitionState {
    /// Advance the transition for `(active_key, order)` at `now`.
    ///
    /// Returns `(progress, direction, is_animating)` where `progress` is in
    /// `[0.0, 1.0]` (`1.0` = settled) and `direction` is `+1.0` (forward) or
    /// `-1.0` (backward).
    pub(crate) fn sync_and_step(
        &mut self,
        active_key: u64,
        order: isize,
        duration: Duration,
        now: Instant,
    ) -> (f32, f32, bool) {
        if !self.initialized {
            self.initialized = true;
            self.last_key = active_key;
            self.last_order = order;
            self.direction = 1.0;
            self.track.snap_value(1.0);
            return (1.0, 1.0, false);
        }

        if active_key != self.last_key {
            self.direction = if order >= self.last_order { 1.0 } else { -1.0 };
            self.last_key = active_key;
            self.last_order = order;
            if duration.is_zero() {
                self.track.snap_value(1.0);
                return (1.0, self.direction, false);
            }
            // Latch the first frame so heavy tab mounts (terminals, virtual
            // lists) don't swallow the opening frames of the glide.
            self.track
                .start_from([0.0], [1.0], duration, SPRING_PAGE_GLIDE, now, true);
        } else {
            self.last_order = order;
            self.track.advance(now);
        }

        let running = self.track.is_running();
        let progress = if running {
            self.track.value().clamp(0.0, 1.0)
        } else {
            1.0
        };
        (progress, self.direction, running)
    }
}

/// Declarative wrapper that plays a subtle directional slide + opacity fade
/// whenever `active_key` changes.
#[derive(IntoElement)]
pub struct TabContentTransition {
    id: ElementId,
    active_key: u64,
    order: isize,
    axis: TabSlideAxis,
    distance: f32,
    min_opacity: f32,
    duration: Duration,
    style: StyleRefinement,
    child: AnyElement,
}

impl TabContentTransition {
    /// Horizontal tab-content transition (for top tab bars).
    pub fn horizontal(
        id: impl Into<ElementId>,
        active_key: u64,
        order: usize,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            active_key,
            order: order as isize,
            axis: TabSlideAxis::Horizontal,
            distance: 22.0,
            min_opacity: 0.2,
            duration: Duration::from_millis(300),
            style: StyleRefinement::default(),
            child: child.into_any_element(),
        }
    }

    /// Vertical tab-content transition (for left navigation sidebars).
    pub fn vertical(
        id: impl Into<ElementId>,
        active_key: u64,
        order: usize,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            active_key,
            order: order as isize,
            axis: TabSlideAxis::Vertical,
            distance: 16.0,
            min_opacity: 0.05,
            duration: Duration::from_millis(300),
            style: StyleRefinement::default(),
            child: child.into_any_element(),
        }
    }

    /// Override the slide distance in logical pixels.
    #[allow(dead_code)]
    pub fn distance(mut self, distance: f32) -> Self {
        self.distance = distance.max(0.0);
        self
    }

    /// Override the starting opacity at `progress = 0.0` (`0.0..=1.0`).
    #[allow(dead_code)]
    pub fn min_opacity(mut self, opacity: f32) -> Self {
        self.min_opacity = opacity.clamp(0.0, 1.0);
        self
    }

    /// Override the baseline transition duration.
    #[allow(dead_code)]
    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }
}

impl Styled for TabContentTransition {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for TabContentTransition {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id.clone(), cx, |_, _| {
            TabTransitionState::default()
        });
        let now = Instant::now();
        let (progress, direction, running) = state.update(cx, |s, _| {
            s.sync_and_step(self.active_key, self.order, self.duration, now)
        });
        if running {
            window.request_animation_frame();
        }

        let mut inner = div().size_full().relative();
        if running {
            let offset = direction * self.distance * (1.0 - progress);
            // Smoothstep fade completes slightly ahead of the spring's final
            // sub-pixel settle so the page melts in gracefully like iOS.
            let fade = (progress * 1.25).clamp(0.0, 1.0);
            let smooth_fade = fade * fade * (3.0 - 2.0 * fade);
            let opacity = self.min_opacity + (1.0 - self.min_opacity) * smooth_fade;
            inner = inner.opacity(opacity.clamp(0.0, 1.0));
            match self.axis {
                TabSlideAxis::Horizontal => {
                    if offset.abs() > 0.01 {
                        inner = inner.left(px(offset));
                    }
                }
                TabSlideAxis::Vertical => {
                    if offset.abs() > 0.01 {
                        inner = inner.top(px(offset));
                    }
                }
            }
        }
        inner = inner.child(self.child);

        let mut outer = div().size_full().overflow_hidden().relative();
        outer.style().refine(&self.style);
        outer.child(inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn initial_mount_is_settled_without_animation() {
        let mut state = TabTransitionState::default();
        let t0 = Instant::now();
        let (p, dir, running) = state.sync_and_step(10, 0, Duration::from_millis(180), t0);
        assert_eq!(p, 1.0);
        assert_eq!(dir, 1.0);
        assert!(!running);
    }

    #[core::prelude::v1::test]
    fn switching_tabs_animates_directionally_and_settles() {
        let mut state = TabTransitionState::default();
        let t0 = Instant::now();
        let dur = Duration::from_millis(180);

        let _ = state.sync_and_step(1, 0, dur, t0);

        // Move forward (0 -> 2): positive direction, starts at 0.0 (latched).
        let (p0, dir, running) = state.sync_and_step(2, 2, dur, t0);
        assert!(running);
        assert_eq!(dir, 1.0);
        assert!((p0 - 0.0).abs() < 1e-3);

        // First advance latches clock; mid-way progresses between 0 and 1.
        let t1 = t0 + Duration::from_millis(16);
        let _ = state.sync_and_step(2, 2, dur, t1);
        let t_mid = t1 + Duration::from_millis(90);
        let (p_mid, _, running_mid) = state.sync_and_step(2, 2, dur, t_mid);
        assert!(running_mid);
        assert!(p_mid > 0.1 && p_mid < 1.0);

        // Past spring settle window, settles to 1.0 and stops requesting frames.
        let t_end = t1 + Duration::from_millis(900);
        let (p_end, _, running_end) = state.sync_and_step(2, 2, dur, t_end);
        assert!(!running_end);
        assert_eq!(p_end, 1.0);

        // Move backward (2 -> 1): negative direction.
        let (_, dir_back, running_back) = state.sync_and_step(3, 1, dur, t_end);
        assert!(running_back);
        assert_eq!(dir_back, -1.0);
    }
}
