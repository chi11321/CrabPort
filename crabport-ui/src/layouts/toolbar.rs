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

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{prelude::FluentBuilder, *};
use gpui_animation::animation::TransitionExt;

use rust_i18n::t;

use crate::color::*;
use crate::components::context_menu::{ContextMenuController, ContextMenuItem, ContextMenuState};
use crate::components::list_row::mono_font;
use crate::motion::{SPRING_SMOOTH, duration_drawer, speed_multiplier};

pub const TOOLBAR_HEIGHT: f32 = 28.0;
pub const BAR_WIDTH: f32 = 64.0;
pub const BAR_HEIGHT: f32 = 4.0;

const TOOLBAR_ITEM_ENTER_MS: f32 = 220.0;
const TOOLBAR_ITEM_EXIT_MS: f32 = 170.0;
const TOOLBAR_ITEM_SLIDE_PX: f32 = 20.0;

struct ToolbarSlideState {
    present: bool,
    from: f32,
    to: f32,
    cur: f32,
    started_at: Option<Instant>,
    duration: Duration,
    running: bool,
}

impl ToolbarSlideState {
    fn new(present: bool) -> Self {
        let v = if present { 1.0 } else { 0.0 };
        Self {
            present,
            from: v,
            to: v,
            cur: v,
            started_at: None,
            duration: Duration::ZERO,
            running: false,
        }
    }

    fn advance(&mut self, now: Instant) {
        if !self.running {
            return;
        }
        let Some(started_at) = self.started_at else {
            self.started_at = Some(now);
            self.cur = self.from;
            return;
        };
        let elapsed = now.saturating_duration_since(started_at);
        if self.duration.is_zero() || elapsed >= self.duration {
            self.cur = self.to;
            self.running = false;
            return;
        }
        let t = (elapsed.as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0);
        // EaseOutCubic: responsive lift-in / smooth slide-out.
        let eased = 1.0 - (1.0 - t).powi(3);
        self.cur = self.from + (self.to - self.from) * eased;
    }
}

/// Animated presence wrapper for any toolbar item: slides strictly along the
/// Y-axis — UP from below the bottom bar (`+20px → 0px`, `opacity 0 → 1`) when
/// appearing, and DOWN out the bottom (`0px → +20px`, `opacity 1 → 0`) when
/// disappearing, with no X-axis motion or horizontal width animation.
#[derive(IntoElement)]
pub struct ToolbarSlideItem {
    id: ElementId,
    present: bool,
    gap_right: f32,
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
            child,
        }
    }
}

impl RenderOnce for ToolbarSlideItem {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let init_present = self.present;
        let state = window.use_keyed_state(self.id, cx, |_, _| ToolbarSlideState::new(init_present));

        let (p, running) = {
            let idle = {
                let r = state.read(cx);
                (!r.running && r.present == self.present).then_some(r.cur)
            };
            if let Some(cur) = idle {
                (cur, false)
            } else {
                state.update(cx, |s, _| {
                    let now = Instant::now();
                    s.advance(now);
                    if s.present != self.present {
                        s.present = self.present;
                        s.from = s.cur;
                        s.to = if self.present { 1.0 } else { 0.0 };
                        let mult = speed_multiplier();
                        let frac = (s.to - s.from).abs().clamp(0.0, 1.0);
                        let base_ms = if self.present {
                            TOOLBAR_ITEM_ENTER_MS
                        } else {
                            TOOLBAR_ITEM_EXIT_MS
                        };
                        s.duration = Duration::from_secs_f32(
                            (base_ms * mult * frac.max(0.08) / 1000.0).max(0.0),
                        );
                        s.started_at = if self.present && s.cur <= 0.01 {
                            None
                        } else {
                            Some(now)
                        };
                        s.running = frac > f32::EPSILON && !s.duration.is_zero();
                        if !s.running {
                            s.cur = s.to;
                        }
                    }
                    (s.cur.clamp(0.0, 1.0), s.running)
                })
            }
        };

        if running {
            window.request_animation_frame();
        }
        if !self.present && p <= 0.001 && !running {
            return div().w_0().overflow_hidden().into_any_element();
        }
        let Some(child) = self.child else {
            return div().w_0().overflow_hidden().into_any_element();
        };

        let slide_y = (1.0 - p) * TOOLBAR_ITEM_SLIDE_PX;

        div()
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .flex_shrink_0()
            .overflow_hidden()
            .when(self.gap_right > 0.0, |el| el.mr(px(self.gap_right)))
            .child(
                div()
                    .relative()
                    .top(px(slide_y))
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .opacity(p)
                    .child(child),
            )
            .into_any_element()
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

/// Render the toolbar framework.
///
/// The toolbar's overall height animates between `TOOLBAR_HEIGHT` and `0`
/// based on whether any slot produced visible content — fast out, soft in
/// (250ms EaseOutQuad), so the bar appears to react immediately instead of
/// dawdling through the first half of the travel.
pub fn render_toolbar(props: ToolbarProps) -> impl IntoElement {
    // Evaluate every slot so toggling a slot OFF in the context menu still
    // hands its live element to `ToolbarSlideItem` while it slides smoothly
    // down out of the toolbar.
    let mut any_visible_slot = false;
    let mut slot_items: Vec<AnyElement> = Vec::with_capacity(props.slots.len());
    for slot in &props.slots {
        let rendered = (slot.render)();
        let is_present = slot.visible && rendered.is_some();
        if is_present {
            any_visible_slot = true;
        }
        slot_items.push(
            ToolbarSlideItem::new(
                ElementId::Name(format!("toolbar-slot-slide-{}", slot.id).into()),
                is_present,
                16.0,
                rendered,
            )
            .into_any_element(),
        );
    }
    let has_trailing = !props.trailing.is_empty();
    let show_toolbar = any_visible_slot || has_trailing;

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
                    .child(
                        div()
                            .size_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .px_3()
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
                                        .pr_3()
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
