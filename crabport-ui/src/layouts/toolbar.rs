//! Bottom toolbar framework.
//!
//! This module is intentionally *generic*: it knows how to lay out a
//! horizontal strip of slots with a gear button on the right that opens a
//! context menu for toggling each slot's visibility. It does NOT know what
//! the slots actually render — that's the caller's responsibility (see
//! `crabport-ui/src/views/terminal/toolbar.rs` for the terminal-tab
//! concrete toolbar, and the SFTP tab uses the same framework to render
//! transfer progress + a "history" toggle).
//!
//! ## Framework / caller contract
//!
//! - The caller passes a `Vec<ToolbarSlot>` describing every *possible*
//!   slot: its stable id, the label shown in the ctxmenu, its current
//!   visibility, and a closure that builds its element tree.
//! - The caller also passes an `on_toggle` closure that's invoked when
//!   the user picks a slot in the ctxmenu. The caller is responsible for
//!   persisting the new visibility (e.g. to `config.toml`); the framework
//!   just dispatches the toggle and re-renders on the next frame.
//! - The toolbar's overall open/closed state is derived: it's shown iff
//!   at least one slot is both *visible* and *non-empty* (i.e. the slot's
//!   render closure returned `Some`). This matches the old behavior where
//!   the terminal toolbar stayed hidden until metrics loaded.
//!
//! ## Layout
//!
//! ```text
//! ┌────────────────────────────────────────────────────────────┐
//! │ ● 12ms │ ▮ 2.1G/16G │ CPU 5% │ 💾 80% │ ↑1.2K ↓4K │ [⚙]    │
//! └────────────────────────────────────────────────────────────┘
//! ```
//!
//! The gear icon opens a context menu whose items are the slot labels,
//! each prefixed with a checkmark when the slot is currently visible.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gpui::{prelude::FluentBuilder, *};
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;

use crabport_core::t;

use crate::color::*;
use crate::components::context_menu::{ContextMenuController, ContextMenuItem, ContextMenuState};
use crate::components::list_row::mono_font;
use crate::motion::{EASE_FLUID, EASE_STANDARD, SPRING_SMOOTH, duration_drawer};

pub const TOOLBAR_HEIGHT: f32 = 28.0;
pub const BAR_WIDTH: f32 = 64.0;
pub const BAR_HEIGHT: f32 = 4.0;

/// Y-only presence durations (used for bulk loads / tab switches).
const TOOLBAR_ITEM_Y_ENTER: Duration = Duration::from_millis(220);
const TOOLBAR_ITEM_Y_EXIT: Duration = Duration::from_millis(170);
/// Deliberate, silky X-axis + Y-axis durations when an individual toolbar slot
/// is toggled on/off so neighboring monitors glide smoothly horizontally.
const TOOLBAR_ITEM_X_ENTER: Duration = Duration::from_millis(340);
const TOOLBAR_ITEM_X_EXIT: Duration = Duration::from_millis(280);
const TOOLBAR_ITEM_SLIDE_PX: f32 = 20.0;

/// Animated presence wrapper for toolbar items:
/// - Always glides vertically (`+20px → 0px`, `opacity 0 → 1`) on enter and
///   back down (`0px → +20px`, `opacity 1 → 0`) on exit.
/// - When `animate_x` is `true` (individual toggle on/off), simultaneously
///   eases its measured outer width and trailing margin (`0px ↔ measured_w`,
///   `0px ↔ gap_right`) with `EaseInOutCubic` so sibling monitors glide
///   smoothly along the X-axis instead of snapping.
/// - When `animate_x` is `false` (bulk load / tab switch), keeps natural width
///   immediately with no horizontal accordion stretch.
#[derive(IntoElement)]
pub struct ToolbarSlideItem {
    id: ElementId,
    present: bool,
    gap_right: f32,
    animate_x: bool,
    child: Option<AnyElement>,
}

impl ToolbarSlideItem {
    pub fn new(
        id: impl Into<ElementId>,
        present: bool,
        gap_right: f32,
        child: Option<AnyElement>,
    ) -> Self {
        Self {
            id: id.into(),
            present,
            gap_right,
            animate_x: false,
            child,
        }
    }

    /// Control whether enter/exit also animates horizontal width & margin so
    /// sibling items shift along the X-axis (`true` for individual toggles,
    /// `false` for bulk loads / tab switches).
    pub fn animate_x(mut self, animate_x: bool) -> Self {
        self.animate_x = animate_x;
        self
    }
}

impl RenderOnce for ToolbarSlideItem {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let visible = self.present && self.child.is_some();
        let width_key = ElementId::NamedChild(self.id.clone().into(), "__toolbar_natural_w".into());
        let width_cell = window
            .use_keyed_state(width_key, cx, |_, _| Rc::new(Cell::new(0.0_f32)))
            .read(cx)
            .clone();

        let sample = if self.animate_x {
            Presence::new(self.id, visible, TOOLBAR_ITEM_X_ENTER, EASE_STANDARD)
                .exit(TOOLBAR_ITEM_X_EXIT, EASE_STANDARD)
                .latch_enter(true)
                .sample(window, cx)
        } else {
            Presence::new(self.id, visible, TOOLBAR_ITEM_Y_ENTER, EASE_FLUID)
                .exit(TOOLBAR_ITEM_Y_EXIT, EASE_FLUID)
                .latch_enter(true)
                .sample(window, cx)
        };

        if !sample.is_mounted() || self.child.is_none() {
            return div().w_0().overflow_hidden().into_any_element();
        }

        let p = sample.progress.clamp(0.0, 1.0);
        let settled = p >= 0.999 && visible;
        let measured_w = width_cell.get();
        let dy = TOOLBAR_ITEM_SLIDE_PX * (1.0 - p);

        // Zero-cost prepaint probe attached to the unconstrained `flex_shrink_0`
        // inner box so even at `outer.w(0)` on frame 0 (`latch_enter`) Taffy
        // computes the child's exact natural width before frame 1 begins expanding.
        let measure_probe = canvas(
            move |bounds, _window, _cx| {
                let w = f32::from(bounds.size.width);
                if w > 0.5 {
                    width_cell.set(w);
                }
            },
            |_bounds, _state, _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let mut inner = div()
            .relative()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0();
        if !settled {
            inner = inner.opacity(p);
            if dy.abs() > 0.01 {
                inner = inner.top(px(dy));
            }
        }
        if let Some(child) = self.child {
            inner = inner.child(child);
        }
        inner = inner.child(measure_probe);

        let mut outer = div()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .overflow_hidden();

        if settled || !self.animate_x {
            if self.gap_right > 0.0 {
                outer = outer.mr(px(self.gap_right));
            }
        } else {
            outer = outer.w(px((measured_w * p).max(0.0)));
            if self.gap_right > 0.0 {
                outer = outer.mr(px((self.gap_right * p).max(0.0)));
            }
        }

        outer.child(inner).into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Status colors (used by the terminal concrete toolbar below)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
pub(crate) fn status_color(status: crabport_terminal::terminal::RemoteStatus) -> u32 {
    use crabport_terminal::terminal::RemoteStatus;
    match status {
        RemoteStatus::Local => term_bright_black(),
        RemoteStatus::Connected => term_green(),
        RemoteStatus::Connecting => term_yellow(),
        RemoteStatus::Disconnected => term_red(),
    }
}

/// Accent color for progress bar fills — read live so theme changes are
/// picked up without a recompile.
#[allow(dead_code)]
pub(crate) fn color_accent() -> u32 {
    term_blue()
}

// ---------------------------------------------------------------------------
// ToolbarSlot — one unit of toolbar content
// ---------------------------------------------------------------------------

/// A single slot in the toolbar.
///
/// `id` must be stable across renders — it's used as the ctxmenu item
/// discriminator and is passed to `on_toggle`. Use a `&'static str` literal
/// (e.g. `"latency"`, `"cpu"`, `"sftp_history"`).
///
/// `visible` is the *caller-controlled* visibility (driven by config).
/// The framework additionally hides the slot when `render` returns
/// `None`, so a slot that has no data (e.g. CPU stats before the first
/// monitor tick) doesn't take up space even when its config flag is on.
///
/// `render` is called every frame the toolbar is painted. Returning
/// `None` means "no content this frame" — the framework will skip this
/// slot without leaving a gap.
#[derive(Clone)]
pub struct ToolbarSlot {
    pub id: &'static str,
    pub label: SharedString,
    pub visible: bool,
    pub render: Rc<dyn Fn() -> Option<AnyElement>>,
}

impl ToolbarSlot {
    pub fn new(
        id: &'static str,
        label: impl Into<SharedString>,
        visible: bool,
        render: impl Fn() -> Option<AnyElement> + 'static,
    ) -> Self {
        Self {
            id,
            label: label.into(),
            visible,
            render: Rc::new(render),
        }
    }
}

// ---------------------------------------------------------------------------
// ToolbarProps — everything the framework needs to render
// ---------------------------------------------------------------------------

/// Props passed to [`render_toolbar`].
///
/// The caller builds a fresh `ToolbarProps` every render. The framework
/// doesn't hold state between frames — visibility lives in the caller's
/// config, and the ctxmenu's open/dismiss state is handled by the global
/// [`ContextMenuController`].
pub struct ToolbarProps {
    /// Slots in left-to-right display order. Hidden slots (`visible ==
    /// false` or `render == None`) are dropped from the layout.
    pub slots: Vec<ToolbarSlot>,
    /// Invoked when the user clicks a slot's entry in the ctxmenu. The
    /// closure receives the slot's `id` so the caller can flip the
    /// matching config flag. The caller is responsible for persisting
    /// the change.
    pub on_toggle: Rc<dyn Fn(&str, &mut App) + 'static>,
    /// Entity of the global context-menu controller. Used to show the
    /// slot-toggle menu when the user clicks the gear icon. If `None`,
    /// the gear button is hidden (no toggling).
    pub context_menu: Option<Entity<ContextMenuController>>,
    /// Extra right-aligned children rendered *before* the gear icon.
    /// Used by callers that want toolbar-internal actions that aren't
    /// toggleable (e.g. an "SFTP history" toggle button that flips
    /// a panel rather than a slot).
    pub trailing: Vec<AnyElement>,
}

impl ToolbarProps {
    pub fn new(on_toggle: impl Fn(&str, &mut App) + 'static) -> Self {
        Self {
            slots: Vec::new(),
            on_toggle: Rc::new(on_toggle),
            context_menu: None,
            trailing: Vec::new(),
        }
    }

    pub fn slot(mut self, slot: ToolbarSlot) -> Self {
        self.slots.push(slot);
        self
    }

    pub fn context_menu(mut self, cm: Entity<ContextMenuController>) -> Self {
        self.context_menu = Some(cm);
        self
    }

    pub fn trailing(mut self, el: impl IntoElement) -> Self {
        self.trailing.push(el.into_any_element());
        self
    }
}

// ---------------------------------------------------------------------------
// render_toolbar — the framework entry point
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ToolbarBatchState {
    was_shown: bool,
    prev_any_slot: bool,
    prev_present: HashMap<&'static str, bool>,
    /// Per-slot decision on whether its current enter/exit transition should
    /// animate horizontal width + margin (`true` when a single slot changes
    /// while the toolbar is already open; `false` on bulk loads / tab switches).
    animate_x: HashMap<&'static str, bool>,
}

#[derive(IntoElement)]
struct ToolbarElement {
    props: ToolbarProps,
}

impl RenderOnce for ToolbarElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let props = self.props;
        // Evaluate every slot so toggling a slot OFF in the context menu still
        // hands its live element to `ToolbarSlideItem` while it slides smoothly
        // down out of the toolbar.
        let mut any_visible_slot = false;
        let mut evaluated: Vec<(&'static str, bool, Option<AnyElement>)> =
            Vec::with_capacity(props.slots.len());
        for slot in &props.slots {
            let rendered = (slot.render)();
            let is_present = slot.visible && rendered.is_some();
            if is_present {
                any_visible_slot = true;
            }
            evaluated.push((slot.id, is_present, rendered));
        }
        let has_trailing = !props.trailing.is_empty();
        let show_toolbar = any_visible_slot || has_trailing;

        // Track slot presence deltas across renders to distinguish an
        // individual toggle (1 slot changed while toolbar already had slots
        // visible → smooth X-axis sibling glide) from bulk loads / tab switches
        // (toolbar just opened, came from a tab with no metric slots, or 2+
        // slots flipped together → Y-only slide).
        let batch_state =
            window.use_keyed_state("toolbar-slot-batch-state", cx, |_, _| {
                ToolbarBatchState::default()
            });
        let animate_x_flags: Vec<bool> = batch_state.update(cx, |st, _| {
            let changed: Vec<(usize, &'static str)> = evaluated
                .iter()
                .enumerate()
                .filter_map(|(idx, &(id, present, _))| {
                    let prev = st.prev_present.get(id).copied().unwrap_or(false);
                    (prev != present).then_some((idx, id))
                })
                .collect();

            if !changed.is_empty() {
                let single_toggle = st.was_shown && st.prev_any_slot && changed.len() == 1;
                for (idx, id) in changed {
                    // Only play X-axis width/margin glide when toggling this
                    // slot actually shifts at least one visible sibling to its
                    // right; a lone slot or the rightmost slot uses Y-only.
                    let has_visible_sibling_right = evaluated[idx + 1..]
                        .iter()
                        .any(|&(_, present, _)| present);
                    st.animate_x
                        .insert(id, single_toggle && has_visible_sibling_right);
                }
            }

            st.was_shown = show_toolbar;
            st.prev_any_slot = any_visible_slot;
            for &(id, present, _) in &evaluated {
                st.prev_present.insert(id, present);
            }

            evaluated
                .iter()
                .map(|&(id, _, _)| st.animate_x.get(id).copied().unwrap_or(false))
                .collect()
        });

        let slot_items: Vec<AnyElement> = evaluated
            .into_iter()
            .zip(animate_x_flags)
            .map(|((id, is_present, rendered), animate_x)| {
                ToolbarSlideItem::new(
                    ElementId::Name(format!("toolbar-slot-slide-{id}").into()),
                    is_present,
                    16.0,
                    rendered,
                )
                .animate_x(animate_x)
                .into_any_element()
            })
            .collect();

        let on_toggle = props.on_toggle.clone();
        let context_menu = props.context_menu.clone();
        // Snapshot the slot list for the ctxmenu builder (which runs on click,
        // not at render time).
        let slots_snapshot = props.slots.clone();
        let trailing = props.trailing;

        div()
            .id("terminal-toolbar")
            .w_full()
            .overflow_hidden()
            .border_t_1()
            .with_transition("terminal-toolbar-height")
            .transition_when_else(
                show_toolbar,
                duration_drawer(),
                SPRING_SMOOTH,
                |el| el.h(px(TOOLBAR_HEIGHT)),
                |el| el.h_0(),
            )
            .bg(bg_tab_bar_rgba())
            .border_b_1()
            .border_color(border_rgba())
            .when(show_toolbar, |el| {
                let bar_bg = bg_tab_bar();
                el.child(
                    div()
                        .relative()
                        .w_full()
                        .min_w_0()
                        .h(px(TOOLBAR_HEIGHT))
                        .overflow_hidden()
                        .font_family(mono_font())
                        .text_color(rgb(text_muted()))
                        // Base layer: left-aligned metric & progress slots (each
                        // manages its own slide-up/down presence + trailing gap).
                        // Left inset aligns visually with the titlebar's leftmost
                        // element (brand icon on Win/Linux, traffic light on macOS).
                        .child(
                            div()
                                .size_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .pl(px(if cfg!(target_os = "macos") { 14.0 } else { 16.0 }))
                                .pr_3()
                                .overflow_hidden()
                                .children(slot_items),
                        )
                        // Top overlay layer: right-aligned trailing action buttons.
                        // Pinned to the right edge above the base layer so when
                        // horizontal space is tight, the action buttons stay fully
                        // visible and cleanly cover the overflowing left content
                        // instead of getting pushed off-screen.
                        .when(has_trailing, |el| {
                            let fade_mask = linear_gradient(
                                90.0,
                                linear_color_stop(rgba((bar_bg << 8) | 0x00), 0.0),
                                linear_color_stop(rgb(bar_bg), 1.0),
                            );
                            el.child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .right_0()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .child(div().w(px(16.0)).h_full().bg(fade_mask))
                                    .child(
                                        div()
                                            .h_full()
                                            .pl_1()
                                            // `11px` + half of the 22px trailing button = 22px from
                                            // the right edge, aligning its icon center directly beneath
                                            // the titlebar's rightmost button (`pr_1` 4px + 18px = 22px).
                                            .pr(px(11.0))
                                            .bg(rgb(bar_bg))
                                            .occlude()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_3()
                                            .children(trailing),
                                    ),
                            )
                        })
                        // Right-click anywhere on the toolbar opens the
                        // slot-visibility context menu. This replaces the
                        // earlier gear button — same menu, but discoverable
                        // via the conventional right-click gesture and without
                        // taking up toolbar real estate.
                        .when_some(context_menu, |el, cm| {
                            el.on_mouse_down(MouseButton::Right, move |event, _w, cx| {
                                show_slot_menu(&cm, &slots_snapshot, event.position, &on_toggle, cx);
                            })
                        }),
                )
            })
    }
}

/// Render the toolbar framework.
///
/// The toolbar's overall height animates between `TOOLBAR_HEIGHT` and `0`
/// based on whether any slot produced visible content.
pub fn render_toolbar(props: ToolbarProps) -> impl IntoElement {
    ToolbarElement { props }
}

// ---------------------------------------------------------------------------
// Right-click ctxmenu — show the slot-visibility menu
// ---------------------------------------------------------------------------

/// Show the slot-visibility context menu at `pos` (window-relative pixels).
///
/// Each slot becomes one menu item, prefixed with `✓` when the slot is
/// currently visible. Clicking an item flips that slot via `on_toggle`,
/// which the caller turns into a config write, AND re-shows the menu with
/// the updated checkmarks — this is a **sticky** menu (see
/// `ContextMenuState::sticky`), so the user can toggle multiple slots in
/// a row without re-right-clicking. The menu closes on backdrop click.
///
/// This is invoked from the toolbar's right-click handler. It mirrors the
/// SFTP panel's `cm.update(cx, |c, cx| c.show(...))` pattern, plus the
/// sticky re-show loop.
pub(crate) fn show_slot_menu(
    cm: &Entity<ContextMenuController>,
    slots: &[ToolbarSlot],
    pos: Point<Pixels>,
    on_toggle: &Rc<dyn Fn(&str, &mut App) + 'static>,
    cx: &mut App,
) {
    let items = build_slot_items(slots, on_toggle, cm, pos);
    cm.update(cx, |c, cx| {
        c.show(
            ContextMenuState {
                position: pos,
                header: Some(t!("toolbar.gear_header").to_string().into()),
                items,
                sticky: true,
                ..ContextMenuState::default()
            },
            cx,
        );
    });
}

/// Build the menu items for the slot-visibility menu.
///
/// Each item's click handler:
///   1. Invokes `on_toggle(id, cx)` to flip the config flag.
///   2. Flips the matching slot's `visible` field in the captured snapshot.
///   3. Replaces the current menu's items in-place (without re-playing the
///      open animation) so the checkmarks update instantly. We do NOT call
///      `ContextMenuController::show` here — that would reset the
///      gpui-animation transition state and replay the pop-in animation,
///      causing the flicker the user reported. Instead we poke the items
///      directly via `update_state_items`, which keeps the menu open with
///      the new items and no animation replay.
fn build_slot_items(
    slots: &[ToolbarSlot],
    on_toggle: &Rc<dyn Fn(&str, &mut App) + 'static>,
    cm: &Entity<ContextMenuController>,
    pos: Point<Pixels>,
) -> Vec<ContextMenuItem> {
    let mut items: Vec<ContextMenuItem> = Vec::with_capacity(slots.len());
    for slot in slots {
        let id = slot.id;
        let label = slot.label.clone();
        let checked = slot.visible;
        let display_label = if checked {
            format!("✓  {label}")
        } else {
            format!("     {label}")
        };
        let on_toggle = on_toggle.clone();
        let cm = cm.clone();
        let slots_snapshot: Vec<ToolbarSlot> = slots.to_vec();
        items.push(ContextMenuItem::new(display_label, move |_w, cx| {
            // 1. Flip the config flag.
            on_toggle(id, cx);
            // 2. Flip the matching slot's `visible` in the snapshot, so the
            //    re-shown menu's checkmark matches the new reality.
            let mut updated = slots_snapshot.clone();
            if let Some(s) = updated.iter_mut().find(|s| s.id == id) {
                s.visible = !s.visible;
            }
            // 3. Build the new items and poke them into the controller's
            //    current state without replaying the open animation.
            let new_items = build_slot_items(&updated, &on_toggle, &cm, pos);
            cm.update(cx, |c, cx| {
                c.replace_items(new_items, cx);
            });
        }));
    }
    items
}

// Note: an earlier gear-button that opened the slot-visibility ctxmenu on
// left-click was removed — `with_transition` wraps the element in an
// `AnimatedWrapper` that doesn't expose `Div`'s mouse-listener API, and
// clicks never reliably reached the handler. Right-click-on-toolbar is the
// supported gesture.

// ---------------------------------------------------------------------------
// Shared formatting helpers — re-exported for concrete toolbar impls
// ---------------------------------------------------------------------------

/// Format used/total as e.g. "2.1G / 16.0G" or "512.0M / 8.0G"
pub fn format_memory(used: u64, total: u64) -> String {
    let (used_val, used_unit) = human_bytes(used);
    let (total_val, total_unit) = human_bytes(total);
    format!(
        "{:.1}{} / {:.1}{}",
        used_val, used_unit, total_val, total_unit
    )
}

pub fn human_bytes(bytes: u64) -> (f64, &'static str) {
    let b = bytes as f64;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if b >= GB {
        (b / GB, "G")
    } else if b >= MB {
        (b / MB, "M")
    } else if b >= KB {
        (b / KB, "K")
    } else {
        (b, "B")
    }
}

pub fn format_rate(bytes_per_sec: u64) -> String {
    let (val, unit) = human_bytes(bytes_per_sec);
    format!("{:.1}{}/s", val, unit)
}

/// Format a `done / total` byte ratio for display, e.g. "2.1M / 8.0M".
pub fn format_byte_ratio(done: u64, total: u64) -> String {
    if total == 0 {
        let (d, du) = human_bytes(done);
        format!("{:.1}{}", d, du)
    } else {
        let (d, du) = human_bytes(done);
        let (t, tu) = human_bytes(total);
        format!("{:.1}{} / {:.1}{}", d, du, t, tu)
    }
}

/// Truncate a filesystem path in the *middle*, keeping the head (top-level
/// directory) and tail (filename) visible with `…` between them.
///
/// Lifted verbatim from the previous terminal-toolbar module so the SFTP
/// progress chip keeps its existing behavior.
/// directory) and tail (filename) visible with `…` between them.
///
/// Lifted from the previous terminal-toolbar module so the SFTP progress
/// chip keeps its existing behavior.
///
/// **All measurements are in characters, not bytes.** Paths routinely
/// contain CJK names (e.g. `第二课堂__秦子皓.zip`); slicing a `&str` by a
/// byte offset lands mid-codepoint and panics the whole UI thread.
pub fn truncate_path_middle(path: &str, max: usize) -> String {
    // Take the first / last `n` characters of `s`.
    fn head_chars(s: &str, n: usize) -> String {
        s.chars().take(n).collect()
    }
    fn tail_chars(s: &str, n: usize) -> String {
        let count = s.chars().count();
        s.chars().skip(count.saturating_sub(n)).collect()
    }

    let char_len = path.chars().count();
    if char_len <= max {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let is_absolute = path.starts_with('/');
    let prefix = if is_absolute { "/" } else { "" };
    let prefix_len = prefix.chars().count();

    if parts.len() >= 3 {
        let head = parts[0];
        let tail = *parts.last().unwrap();
        let head_len = head.chars().count();
        let candidate = format!("{prefix}{head}/…/{tail}");
        if candidate.chars().count() <= max {
            return candidate;
        }
        let budget = max.saturating_sub(prefix_len + head_len + 4); // "/…/…"
        if budget > 4 {
            let half = budget / 2;
            if tail.chars().count() > budget {
                let keep_head = head_chars(tail, half);
                let keep_tail = tail_chars(tail, half);
                return format!("{prefix}{head}/…/{keep_head}…{keep_tail}");
            }
        }
        let tail_budget = max.saturating_sub(prefix_len + head_len + 3); // "/…"
        let cut = tail_budget.saturating_sub(1).max(1);
        return format!("{prefix}{head}/…/{}…", head_chars(tail, cut));
    }

    let cut = max.saturating_sub(1);
    let half = cut / 2;
    if char_len > cut {
        let head = head_chars(path, half);
        let tail = tail_chars(path, half);
        return format!("{head}…{tail}");
    }
    head_chars(path, cut) + "…"
}

#[cfg(test)]
mod tests {
    use super::truncate_path_middle;

    #[test]
    fn short_paths_are_returned_unchanged() {
        assert_eq!(truncate_path_middle("/a/b.txt", 40), "/a/b.txt");
        assert_eq!(truncate_path_middle("第二课堂.zip", 40), "第二课堂.zip");
    }

    /// Regression: a CJK path used to panic the UI thread because the
    /// multi-segment branch sliced `&tail[..n]` by *byte* offset.
    #[test]
    fn cjk_paths_truncate_without_panicking() {
        let path = "/Users/weed/课程/第二课堂__秦子皓_2208210127.zip";
        let out = truncate_path_middle(path, 20);
        assert!(
            out.chars().count() <= 20,
            "output wider than the limit: {out:?}"
        );
        assert!(out.contains('…'), "expected an ellipsis: {out:?}");
    }

    #[test]
    fn cjk_filename_without_directories_truncates_by_char() {
        assert_eq!(
            truncate_path_middle("文件名称非常长的一个文件.txt", 10),
            "文件名称….txt"
        );
    }
}
