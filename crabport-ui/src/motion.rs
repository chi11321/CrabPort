//! Motion & layout tokens — the single source of truth for animation
//! durations, easing curves, and corner radii across the whole UI.
//!
//! ## Why a tokens module?
//!
//! Before this module, durations and easings were sprinkled as inline
//! `Duration::from_millis(...)` and ad-hoc `Linear` / `EaseInOutQuad` /
//! `EaseInOutCubic` / `EaseOutQuad` choices at every call site. That made
//! the UI feel inconsistent — a dropdown opened in 250 ms on `EaseInOutQuad`
//! while the dialog next to it faded in 150 ms on `Linear`, and the context
//! menu mixed both. The values also drifted over time (hover transitions
//! ranged from 100 ms to 120 ms to 150 ms depending on the file).
//!
//! This module centralizes them. Call sites should pull a named token
//! instead of inventing a number:
//!
//! ```ignore
//! use gpui_animation::animation::TransitionExt;
//! use crate::motion::{duration_base, EASE_STANDARD};
//!
//! div()
//!     .transition_when_else(
//!         open,
//!         duration_base(),
//!         EASE_STANDARD,
//!         |el| el.opacity(1.0),
//!         |el| el.opacity(0.0),
//!     )
//! ```
//!
//! ## Token taxonomy
//!
//! Durations are tuned for an interactive desktop app (≈120 Hz UI thread).
//! Every `duration_*()` token reads the live speed multiplier from
//! [`set_speed_multiplier`], so changing [`AnimationSpeed`] in config scales
//! them uniformly:
//!
//! | Token                | Baseline ms | Use for                                    |
//! |----------------------|-------------|--------------------------------------------|
//! | `duration_instant()` | 0           | State changes that should appear immediate |
//! |                      |             | but still ride the transition cache (e.g.  |
//! |                      |             | disabled text color).                      |
//! | `duration_fast()`    | 100         | Micro-interactions: hover bg / opacity on  |
//! |                      |             | list rows, menu items, small chips.        |
//! | `duration_base()`    | 150         | Default for most state transitions: dialog |
//! |                      |             | fade, overlay dim, input border, tooltip.  |
//! | `duration_moderate()`| 200         | Open/close transitions with rotation or    |
//! |                      |             | height changes: chevrons, collapsible rows.|
//! | `duration_slow()`    | 250         | Larger state flips: dropdown menu open,    |
//! |                      |             | segmented control indicator, button bg.    |
//! | `duration_slower()`  | 320         | Tab indicator slide (multi-step layout     |
//! |                      |             | animation).                                |
//!
//! Easings:
//!
//! - [`EASE_STANDARD`] — `EaseInOutCubic`. The default for almost every
//!   transition. Symmetric accel/decel feels natural for state toggles.
//! - [`EASE_OUT`] — `EaseOutQuad`. For elements entering the viewport
//!   (drop-in, fade-in): starts fast, settles gently.
//! - [`EASE_LINEAR`] — `Linear`. Reserved for progress bars and
//!   continuous-value animations (memory meter, transfer progress) where
//!   easing would feel laggy.
//!
//! Corner radii (use these in place of raw `rounded_*` Tailwind helpers so
//! the visual language stays consistent):
//!
//! | Token         | px | Replaces     | Use for                            |
//! |---------------|----|--------------|------------------------------------|
//! | `RADIUS_XS`   | 2  | `rounded_sm` | Tight inset chips (segment inside  |
//! |               |    |              | a container, dropdown items).      |
//! | `RADIUS_SM`   | 4  | `rounded_md` | Small standalone elements (icon    |
//! |               |    |              | buttons, star toggle).             |
//! | `RADIUS_MD`   | 6  | `rounded_md` | Default for containers (inputs,    |
//! |               |    |              | dropdowns, buttons, tab chips).    |
//! | `RADIUS_LG`   | 8  | `rounded_lg` | Dialogs, command palette, host      |
//! |               |    |              | selector, large surfaces.          |
//! | `RADIUS_FULL` | n/a| `rounded_full`| Pills, dots, knobs.               |
//!
//! Radii are exposed as `gpui::DefiniteLength` so they plug straight into
//! `.rounded(...)`:
//!
//! ```ignore
//! use crate::motion::RADIUS_MD;
//!
//! div().rounded(RADIUS_MD)
//! ```

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use gpui::prelude::ParentElement as _;
use gpui::{Div, ElementId, InteractiveElement as _, IntoElement, Pixels, Styled as _};
use gpui_animation::animation::TransitionExt as _;
use gpui_animation::transition::Transition;
use gpui_animation::transition::general::{EaseInOutCubic, EaseOutCubic, EaseOutQuad, Linear};
pub use gpui_animation::transition::spring::Spring;

// ---------------------------------------------------------------------------
// Durations
// ---------------------------------------------------------------------------
//
// Every `DURATION_*` constant is the *baseline* ("Standard" speed tier)
// value. `duration_*()` returns the live value scaled by the current
// global multiplier (set from `AppearanceConfig::animation_speed` at app
// init and on Settings changes). Call sites should call the function, not
// read the constant — the constant only exists as the tuned reference and
// as the unit-test oracle.
//
// The multiplier is stored as an integer `millis × 1000` (microseconds per
// baseline millisecond) in an `AtomicU32` so motion tokens can be queried
// from any thread without a lock. `1.0×` is stored as `1000` (i.e. every
// baseline ms yields 1000 µs = 1 ms). `0.75×` stores `750`, `1.25×` stores
// `1250`, etc. This sidesteps the lack of `AtomicF32` / `AtomicF64` in
// `std` and keeps the hot path (a `Duration::from_micros` per call)
// allocation-free.

/// Global animation speed multiplier, encoded as `millis × 1000` (µs per
/// baseline ms). `1000` = 1.0×. Set once at app init from
/// `AppearanceConfig::animation_speed` and updated whenever the user
/// changes the Settings dropdown. Reads happen on every `duration_*()`
/// call, so `Ordering::Relaxed` is enough — we only need eventual
/// visibility, not cross-field synchronization.
static SPEED_MICROS_PER_MS: AtomicU32 = AtomicU32::new(1000);

/// Current duration multiplier (`1.0` = Standard, `1.25` = Slow, `0.75` =
/// Fast, `0.5` = Fastest). Used by manual animation loops outside
/// `gpui-animation` (such as the cursor-following card glow).
pub fn speed_multiplier() -> f32 {
    SPEED_MICROS_PER_MS.load(Ordering::Relaxed) as f32 / 1000.0
}

/// Return the baseline duration for `gpui-animation` transitions.
///
/// Global speed scaling is applied uniformly inside `gpui-animation` via
/// [`gpui_animation::set_time_scale`] so BOTH duration-based easing curves
/// AND physics springs (`SPRING_TACTILE` / `SPRING_SMOOTH` / `SPRING_POPOVER`)
/// respond in lockstep without double-scaling duration curves.
fn scale(base: Duration) -> Duration {
    base
}

/// Set the global animation duration multiplier (`1.0` = Standard, `0.5` =
/// Fastest, `1.25` = Slow). Called at app init from
/// `config::snapshot().appearance.animation_speed.multiplier()` and again
/// whenever the user changes the Settings dropdown.
///
/// Updates both CrabPort's local `SPEED_MICROS_PER_MS` (for custom timers like
/// the card glow) AND `gpui_animation::set_time_scale(1.0 / multiplier)` so
/// every spring, easing curve, `Presence`, and `preset::pop` obeys the speed
/// setting immediately.
pub fn set_speed_multiplier(multiplier: f32) {
    if !multiplier.is_finite() || multiplier <= 0.0 {
        return;
    }
    SPEED_MICROS_PER_MS.store((multiplier * 1000.0).round() as u32, Ordering::Relaxed);
    gpui_animation::set_time_scale(1.0 / multiplier);
}

/// Baseline 0 ms ("Standard" tier). For state changes that should appear
/// immediate but still ride the transition cache (e.g. flipping a
/// `disabled` text color). Scaling a zero duration stays zero, so this
/// token is effectively unaffected by `animation_speed`.
pub const DURATION_INSTANT: Duration = Duration::from_millis(0);
/// Live version of [`DURATION_INSTANT`] — apply the current speed
/// multiplier. Always returns zero (scaling a zero duration is a no-op),
/// but kept for symmetry with the other `duration_*` tokens so call sites
/// stay consistent.
pub fn duration_instant() -> Duration {
    scale(DURATION_INSTANT)
}

/// Baseline 60 ms ("Standard" tier) — micro-interactions: hover bg /
/// border / opacity on cards, list rows, menu items, small chips.
pub const DURATION_FAST: Duration = Duration::from_millis(60);
/// Live version of [`DURATION_FAST`] — apply the current speed multiplier.
pub fn duration_fast() -> Duration {
    scale(DURATION_FAST)
}

/// Baseline 85 ms ("Standard" tier) — crisp state transitions: dialog fade,
/// dropdown/menu fade, overlay dim, tab cross-fade.
pub const DURATION_BASE: Duration = Duration::from_millis(85);
/// Live version of [`DURATION_BASE`] — apply the current speed multiplier.
pub fn duration_base() -> Duration {
    scale(DURATION_BASE)
}

/// Baseline 110 ms ("Standard" tier) — compact stateful motion: switch knob,
/// chevrons, segmented control indicator.
pub const DURATION_MODERATE: Duration = Duration::from_millis(110);
/// Live version of [`DURATION_MODERATE`] — apply the current speed
/// multiplier.
pub fn duration_moderate() -> Duration {
    scale(DURATION_MODERATE)
}

/// Baseline 130 ms ("Standard" tier) — panel / sidebar toggle and toolbar
/// reveal.
pub const DURATION_SLOW: Duration = Duration::from_millis(130);
/// Live version of [`DURATION_SLOW`] — apply the current speed multiplier.
pub fn duration_slow() -> Duration {
    scale(DURATION_SLOW)
}

/// Baseline 180 ms ("Standard" tier) — synced multi-step transitions
/// (segmented tab bar indicator + page slide + height expand/shrink).
pub const DURATION_SLOWER: Duration = Duration::from_millis(180);
/// Live version of [`DURATION_SLOWER`] — apply the current speed
/// multiplier.
pub fn duration_slower() -> Duration {
    scale(DURATION_SLOWER)
}

/// Baseline 220 ms ("Standard" tier) — floating popover surfaces (SFTP
/// transfer center, color picker, toolbar disk-usage popover) fading and
/// sliding into place with [`EASE_FLUID`] so open/close feels deliberate and
/// smooth rather than abrupt.
pub const DURATION_POPOVER: Duration = Duration::from_millis(220);
/// Live version of [`DURATION_POPOVER`] — apply the current speed
/// multiplier.
pub fn duration_popover() -> Duration {
    scale(DURATION_POPOVER)
}

/// Baseline 280 ms ("Standard" tier) — large spatial chrome drawers (right
/// side panel, left sidebar, bottom status bar). Paired with [`EASE_FLUID`]
/// so wide panels launch responsively and glide to a feather-soft landing
/// instead of snapping.
pub const DURATION_DRAWER: Duration = Duration::from_millis(280);
/// Live version of [`DURATION_DRAWER`] — apply the current speed
/// multiplier.
pub fn duration_drawer() -> Duration {
    scale(DURATION_DRAWER)
}

// ---------------------------------------------------------------------------
// Easings
// ---------------------------------------------------------------------------
// Easing structs in `gpui_animation::transition::general` are zero-sized
// unit structs, so a single const value of each is enough — callers pass
// it by value (it `Copy`s for free) into the `transition_*` APIs. Use these
// consts instead of importing the raw easing struct so the motion module
// stays the single touch point.

/// The default for almost every transition. Symmetric accel/decel feels
/// natural for state toggles (open/close, hover in/out).
pub const EASE_STANDARD: EaseInOutCubic = EaseInOutCubic;

/// For elements entering the viewport (drop-in, fade-in): starts fast,
/// settles gently. Use for one-directional enter animations; pair with
/// [`EASE_STANDARD`] when the same element also animates out.
pub const EASE_OUT: EaseOutQuad = EaseOutQuad;

/// Fluid deceleration curve for spatial drawers (side panel, sidebar,
/// bottom toolbar) — uses `gpui_animation::transition::general::EaseOutCubic`.
pub const EASE_FLUID: EaseOutCubic = EaseOutCubic;

/// Tactile micro-spring (slight crisp snap, zero cartoonish bounce) for
/// switches, segmented-control indicators, and magnetic hover card lift.
pub const SPRING_TACTILE: Spring = Spring::new(480.0, 34.0);

/// Velvety critically-damped spatial spring for side panels, left sidebar,
/// bottom status bar, and synchronized tab page slides / height transitions.
/// Preserves momentum seamlessly when interrupted mid-flight.
pub const SPRING_SMOOTH: Spring = Spring::new(300.0, 32.0);

/// Nimble, weightless spring for floating popovers, dropdown menus, command
/// palette, context menus, modal dialogs, and toast notifications.
pub const SPRING_POPOVER: Spring = Spring::new(420.0, 34.0);

/// Reserved for values that must never lag the newest reading: pointer
/// hovers, overlays, and continuous-value fills that update many times per
/// second (transfer progress). A slow-polling gauge (memory / CPU meters)
/// settles better on [`EASE_OUT`], where easing reads as a response rather
/// than a delay.
pub const EASE_LINEAR: Linear = Linear;

/// An ease-out that holds its start value for the first `delay` fraction of
/// the duration before playing an `EaseOutQuad` over the remainder.
///
/// This is the "let the frame lead its content" curve: the container starts
/// moving immediately while the wrapped text (or any other content) holds
/// for a beat, then catches up. A closing element reads the same way in
/// reverse — the content lingers briefly before it lets go — so the collapse
/// looks like the drawer yielding around its content rather than a curtain
/// cutting it off.
#[derive(Clone, Copy)]
pub struct DelayedEaseOut {
    /// Fraction of the duration held at the start value, in `[0, 1)`.
    pub delay: f32,
}

impl Transition for DelayedEaseOut {
    fn calculate(&self, t: f32) -> f32 {
        let t = ((t - self.delay) / (1.0 - self.delay).max(f32::EPSILON)).clamp(0.0, 1.0);
        1.0 - (1.0 - t) * (1.0 - t)
    }
}

/// [`DelayedEaseOut`] at a subtle hold used by drawer content that follows
/// its container: the surface leads for 14% of the travel, then the inner
/// content glides and fades in cleanly.
pub const EASE_CONTENT_REVEAL: DelayedEaseOut = DelayedEaseOut { delay: 0.14 };

/// Wrap content that follows its container's show/hide transition with a
/// staggered opacity fade and subtle positional settle (`drift`).
///
/// Opening holds briefly (`EASE_CONTENT_REVEAL`) so the drawer surface leads
/// its content instead of popping in prematurely; closing fades slightly
/// faster so rows disappear cleanly ahead of the shrinking clip edge.
pub fn content_follow(
    id: impl Into<ElementId>,
    show: bool,
    drift: Pixels,
    base: Div,
    content: impl IntoElement,
) -> impl IntoElement {
    let id: ElementId = id.into();
    let has_drift = f32::from(drift).abs() > f32::EPSILON;
    let duration = if show {
        duration_drawer()
    } else {
        duration_slow()
    };
    let mut el = base.id(id.clone()).opacity(if show { 1.0 } else { 0.0 });
    if has_drift {
        el = if show { el.ml_0() } else { el.ml(drift) };
    }
    el.with_transition(id)
        .transition_when_else(
            show,
            duration,
            EASE_CONTENT_REVEAL,
            move |el| {
                let el = el.opacity(1.0);
                if has_drift { el.ml_0() } else { el }
            },
            move |el| {
                let el = el.opacity(0.0);
                if has_drift { el.ml(drift) } else { el }
            },
        )
        .child(content)
}

// ---------------------------------------------------------------------------
// Corner radii
// ---------------------------------------------------------------------------
/// Type returned by every radius token. `Pixels` converts into any
/// `impl Into<AbsoluteLength>` site (including the `Styled::rounded(...)`
/// setter), so the tokens can be passed straight through.
///
/// Prefer these over raw `rounded_sm` / `rounded_md` / `rounded_lg` Tailwind
/// helpers so the visual language stays consistent across surfaces.
pub type Radius = Pixels;

/// 2 px — tight inset chips (segment inside a container, dropdown items,
/// close-icon backgrounds). Drop-in for `rounded_sm` on small inset
/// surfaces.
pub const RADIUS_XS: Radius = gpui::px(2.0);

/// 4 px — small standalone elements (icon buttons, star toggle, segmented
/// control indicator, dropdown items).
pub const RADIUS_SM: Radius = gpui::px(4.0);

/// 6 px — default for containers (inputs, dropdowns, buttons, tab chips,
/// list rows, keybind chips). Slightly rounder than the previous 4 px
/// default so borders read softer at small sizes.
pub const RADIUS_MD: Radius = gpui::px(6.0);

/// 8 px — dialogs, command palette, host selector, large surfaces.
pub const RADIUS_LG: Radius = gpui::px(8.0);

/// Fully rounded — pills, status dots, switch knobs. Use with
/// `.rounded_full()` (the Tailwind helper) rather than a numeric value,
/// since fully-round needs to read the element's own dimension.
pub const RADIUS_FULL: Radius = gpui::px(9999.0);
