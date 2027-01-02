use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::MotionScalar;
use gpui_animation::transition::Transition as _;

use crate::app::{CrabportApp, Tab, TabKind};
use crate::color::*;
use crate::components::button::Button;
use crate::components::window_controls::{HAS_CLIENT_CONTROLS, WindowControls};
use crate::motion::{
    EASE_FLUID, EASE_OUT, RADIUS_MD, SPRING_TACTILE, duration_base, duration_moderate,
};

/// Baseline duration for tabs gliding horizontally into their new slots
/// during drag-reorder or pane-detach preview (mirrors the pane FLIP glide).
const TAB_REORDER_FLIP_DURATION: Duration = Duration::from_millis(240);

/// Horizontal margin between adjacent tabs in `#tabbar-scroll`.
const TAB_SLOT_GAP: f32 = 4.0;

/// Width and height (in logical pixels) of the `+` new-tab button.
/// Matches the `h_8` (`32px`) tab chips so it aligns cleanly beside them.
const ADD_TAB_BTN_SIZE: f32 = 32.0;

/// Width (in logical pixels) of the soft left fade mask shown beside the `+`
/// button when overflowing tabs tuck underneath it.
const ADD_TAB_FADE_WIDTH: f32 = 16.0;

/// Minimum pointer travel (in logical pixels) before a press on a top tab chip
/// promotes into a drag gesture. GPUI's built-in `div` drag threshold is only
/// 2px, which frequently fires on micro-jitter during normal clicks.
const TAB_DRAG_THRESHOLD_PX: f32 = 6.0;

#[inline]
fn exceeds_tab_drag_threshold(origin: Point<Pixels>, current: Point<Pixels>) -> bool {
    let dx = f32::from(current.x - origin.x);
    let dy = f32::from(current.y - origin.y);
    dx * dx + dy * dy >= TAB_DRAG_THRESHOLD_PX * TAB_DRAG_THRESHOLD_PX
}

/// High-bit tag reserving synthetic slot IDs for a split pane previewed in the
/// tab bar before drop (never collides with monotonic `CrabportApp::next_tab_id`).
const DETACH_PREVIEW_ID_BIT: u64 = 1 << 63;

/// Origin of a workspace session drag: either a whole non-Home tab dragged
/// from the top tab bar, or a single split pane dragged from its top-right
/// handle. Both share one drag payload, one ghost chip, one FLIP tab-bar
/// pipeline, and one set of drop handlers across the tab bar and split panes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SessionDragSource {
    Tab { tab_id: u64, kind: TabKind },
    Pane { tab_id: u64, pane_id: u64 },
}

/// Unified drag payload for both tab-bar chips and split-pane drag handles.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct SessionDrag {
    pub source: SessionDragSource,
    pub title: SharedString,
}

impl SessionDrag {
    pub(crate) fn tab(tab_id: u64, kind: TabKind, title: impl Into<SharedString>) -> Self {
        Self {
            source: SessionDragSource::Tab { tab_id, kind },
            title: title.into(),
        }
    }

    pub(crate) fn pane(tab_id: u64, pane_id: u64, title: impl Into<SharedString>) -> Self {
        Self {
            source: SessionDragSource::Pane { tab_id, pane_id },
            title: title.into(),
        }
    }

    /// Stable slot ID inside `AnimatedTabStripState`: existing tab ID for a
    /// tab drag, or a tagged synthetic ID for a split pane previewed in the
    /// tab bar.
    pub(crate) fn slot_id(&self) -> u64 {
        match self.source {
            SessionDragSource::Tab { tab_id, .. } => tab_id,
            SessionDragSource::Pane { pane_id, .. } => DETACH_PREVIEW_ID_BIT | pane_id,
        }
    }

    /// Exclude-id passed to `compute_tab_insert_index` (`Some(tab_id)` when
    /// reordering an existing tab; `None` when inserting a detached pane).
    fn exclude_tab_id(&self) -> Option<u64> {
        match self.source {
            SessionDragSource::Tab { tab_id, .. } => Some(tab_id),
            SessionDragSource::Pane { .. } => None,
        }
    }

    /// Whether dropping this payload onto `(target_tab_id, target_pane_id)` is
    /// a valid split/merge/rearrange operation.
    pub(crate) fn can_drop_on_pane(&self, target_tab_id: u64, target_pane_id: u64) -> bool {
        match self.source {
            SessionDragSource::Tab { tab_id, kind } => {
                kind == TabKind::Terminal && tab_id != target_tab_id
            }
            SessionDragSource::Pane { tab_id, pane_id } => {
                !(tab_id == target_tab_id && pane_id == target_pane_id)
            }
        }
    }
}

impl Render for SessionDrag {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let (icon, icon_color) = match self.source {
            SessionDragSource::Tab {
                kind: TabKind::Home,
                ..
            } => ("icons/house.svg", text_primary()),
            SessionDragSource::Tab {
                kind: TabKind::Sftp,
                ..
            } => ("icons/folder.svg", text_primary()),
            SessionDragSource::Tab {
                kind: TabKind::Terminal,
                ..
            } => ("icons/square-terminal.svg", text_primary()),
            SessionDragSource::Pane { .. } => ("icons/grip-vertical.svg", text_muted()),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .rounded(RADIUS_MD)
            .bg(rgb(surface_active()))
            .border_1()
            .border_color(rgb(input_border_focused()))
            .shadow_md()
            .child(svg().path(icon).size(px(13.0)).text_color(rgb(icon_color)))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(text_primary()))
                    .child(self.title.clone()),
            )
    }
}

/// Active drag preview inside the top tab bar (unified for both tab reorder
/// and split-pane detach).
#[derive(Clone, PartialEq, Eq, Debug)]
struct TabBarDragPreview {
    drag: SessionDrag,
    insert_index: usize,
}

#[derive(Clone)]
struct TabSlot {
    id: u64,
    kind: TabKind,
    title: SharedString,
    exiting: bool,
    from: f32,
    to: f32,
    cur: f32,
    start_at: Instant,
    duration: Duration,
    running: bool,
    // Horizontal FLIP glide offset (relative to the slot's current layout X),
    // driven by `gpui_animation::MotionScalar`.
    x_offset: MotionScalar,
}

#[derive(Default)]
struct AnimatedTabStripState {
    initialized: bool,
    slots: Vec<TabSlot>,
    /// When a split pane is dropped onto its live synthetic preview slot,
    /// rekey that slot to the newly detached real tab ID in place so there is
    /// zero exit collapse or enter bounce.
    pending_detach_handoff: Option<(u64, usize)>,
}

/// Compute the 0-based insertion index among non-Home tabs for a scroll-content
/// local horizontal coordinate `content_x`.
///
/// Uses steady-state slot widths (unaffected by FLIP offsets) so midpoints
/// never jitter while neighboring tabs are gliding aside.
fn compute_tab_insert_index(
    slot_widths: &[(u64, f32)],
    exclude_tab_id: Option<u64>,
    content_x: f32,
) -> usize {
    let mut cursor = 0.0_f32;
    let mut index = 0usize;
    for &(id, width) in slot_widths {
        if exclude_tab_id == Some(id) {
            continue;
        }
        if content_x < cursor + width * 0.5 {
            return index;
        }
        cursor += width + TAB_SLOT_GAP;
        index += 1;
    }
    index
}

fn tab_base_width(kind: TabKind) -> f32 {
    match kind {
        TabKind::Home => 98.0,
        TabKind::Sftp => 100.0,
        TabKind::Terminal => 168.0,
    }
}

/// Animated width and trailing margin for a single tab slot in `#tabbar-scroll`.
/// Shared between slot rendering and `+` button positioning so the `+` button
/// moves in exact lockstep with tab enter/exit animations.
#[inline]
fn tab_slot_anim_metrics(slot: &TabSlot) -> (f32, f32) {
    let base_w = tab_base_width(slot.kind);
    let p = slot.cur;
    let p_clamped = p.clamp(0.0, 1.0);
    // Allow subtle spring overshoot on width while clamping gap.
    let anim_w = (base_w * p.clamp(0.0, 1.04)).max(0.0);
    let anim_mr = TAB_SLOT_GAP * p_clamped;
    (anim_w, anim_mr)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AddButtonLayout {
    /// Horizontal offset inside `#tabbar-scroll-region` (in logical pixels).
    x: f32,
    /// True once tabs reach the right edge of the scroll region and the `+`
    /// button clamps in place instead of moving further right.
    pinned: bool,
    /// How many logical pixels of tab content currently extend behind the `+`
    /// button's left edge (`0.0` when unpinned or scrolled to the far right).
    overlap_px: f32,
}

/// Compute the `+` new-tab button's position and pinning state inside
/// `#tabbar-scroll-region`.
///
/// - When tabs fit within the viewport (`tabs_content_w + btn_size <= viewport_w`),
///   the button hugs the rightmost tab at `x = tabs_content_w` (gliding smoothly
///   with tab enter/exit animations).
/// - Once tabs hit the right boundary, the button pins at
///   `x = viewport_w - btn_size` above the tab layer; `overlap_px` tracks how
///   much tab content currently sits underneath it so the opaque backing and
///   left fade mask appear smoothly only while tabs tuck behind `+`.
fn compute_add_button_layout(
    tabs_content_w: f32,
    scroll_offset_x: f32,
    viewport_w: f32,
    btn_size: f32,
) -> AddButtonLayout {
    let content_w = tabs_content_w.max(0.0);
    if viewport_w <= 1.0 {
        return AddButtonLayout {
            x: content_w,
            pinned: false,
            overlap_px: 0.0,
        };
    }

    let max_x = (viewport_w - btn_size).max(0.0);
    let max_scroll = (content_w + btn_size - viewport_w).max(0.0);
    let effective_scroll_x = scroll_offset_x.clamp(-max_scroll, 0.0);
    let natural_x = (content_w + effective_scroll_x).max(0.0);

    let pinned = content_w > max_x + 0.5;
    let x = natural_x.min(max_x);
    let overlap_px = (natural_x - max_x).max(0.0);

    AddButtonLayout {
        x,
        pinned,
        overlap_px,
    }
}

/// Forward wheel scroll events into `#tabbar-scroll` and notify the parent view
/// so the `+` overlay's overlap mask updates in lockstep with scrolling.
fn handle_tabbar_wheel_scroll(
    scroll_handle: &ScrollHandle,
    view_id: EntityId,
    event: &ScrollEvent,
    window: &Window,
    cx: &mut App,
) {
    let max_x: f32 = scroll_handle.max_offset().x.into();
    if max_x <= 0.5 {
        return;
    }
    let delta = event.delta.pixel_delta(window.line_height());
    let dx: f32 = delta.x.into();
    let dy: f32 = delta.y.into();
    let step = if dx.abs() > 0.01 { dx } else { dy };
    if step.abs() <= 0.01 {
        return;
    }
    let offset = scroll_handle.offset();
    let next_x = (f32::from(offset.x) + step).clamp(-max_x, 0.0);
    if (next_x - f32::from(offset.x)).abs() > 0.01 {
        scroll_handle.set_offset(point(px(next_x), offset.y));
        cx.stop_propagation();
        cx.notify(view_id);
    }
}

impl AnimatedTabStripState {
    /// Reconcile the live scrollable tabs + any active [`TabBarDragPreview`]
    /// through a single unified slot & FLIP pipeline, returning the ordered
    /// `(slot, is_drag_placeholder)` list and whether another frame is needed.
    fn sync_and_step(
        &mut self,
        live_tabs: &[Tab],
        drag_preview: Option<&TabBarDragPreview>,
        now: Instant,
        enter_duration: Duration,
        exit_duration: Duration,
        flip_duration: Duration,
    ) -> (Vec<(TabSlot, bool)>, bool) {
        let animate = !enter_duration.is_zero() && !exit_duration.is_zero();

        // Build the single effective tab order for this frame:
        // - Reordering an existing tab moves it to `insert_index`.
        // - Dragging a split pane inserts a synthetic `Tab` at `insert_index`.
        // Both then run the exact same enter, exit, and FLIP X-glide logic.
        let mut effective_tabs: Vec<Tab> = live_tabs.to_vec();
        let mut placeholder_id: Option<u64> = None;
        if let Some(preview) = drag_preview {
            let pid = preview.drag.slot_id();
            placeholder_id = Some(pid);
            if let Some(pos) = effective_tabs.iter().position(|t| t.id == pid) {
                let moved = effective_tabs.remove(pos);
                let at = preview.insert_index.min(effective_tabs.len());
                effective_tabs.insert(at, moved);
            } else {
                let at = preview.insert_index.min(effective_tabs.len());
                effective_tabs.insert(
                    at,
                    Tab {
                        id: pid,
                        title: preview.drag.title.to_string(),
                        kind: TabKind::Terminal,
                        is_remote: false,
                    },
                );
            }
        }

        if !self.initialized {
            self.initialized = true;
            self.slots = effective_tabs
                .iter()
                .map(|tab| TabSlot {
                    id: tab.id,
                    kind: tab.kind,
                    title: tab.title.clone().into(),
                    exiting: false,
                    from: 1.0,
                    to: 1.0,
                    cur: 1.0,
                    start_at: now,
                    duration: Duration::ZERO,
                    running: false,
                    x_offset: MotionScalar::scalar(0.0),
                })
                .collect();
            let display = self
                .slots
                .iter()
                .cloned()
                .map(|slot| {
                    let is_ph = placeholder_id == Some(slot.id);
                    (slot, is_ph)
                })
                .collect();
            return (display, false);
        }

        // Seamless drop handoff: if a dragged pane just detached into a brand
        // new real tab at `handoff_idx`, rename its existing synthetic preview
        // slot in place so it keeps its live geometry without bouncing.
        if let Some((preview_id, handoff_idx)) = self.pending_detach_handoff.take()
            && let Some(new_tab) = effective_tabs.get(handoff_idx)
            && !self.slots.iter().any(|s| s.id == new_tab.id)
            && let Some(slot) = self.slots.iter_mut().find(|s| s.id == preview_id)
        {
            slot.id = new_tab.id;
            slot.title = new_tab.title.clone().into();
            slot.kind = new_tab.kind;
        }

        // 1. Advance existing enter/exit & FLIP X transitions first so any
        //    mid-flight reversal captures the exact live visual coordinate.
        for slot in &mut self.slots {
            if slot.running {
                if !animate || slot.duration.is_zero() {
                    slot.cur = slot.to;
                    slot.running = false;
                } else {
                    let elapsed = now.saturating_duration_since(slot.start_at);
                    let (raw, finished) = if slot.exiting {
                        let r = EASE_OUT.run(slot.start_at, slot.duration);
                        (
                            r,
                            EASE_OUT.is_finished(slot.start_at, slot.duration)
                                || elapsed >= slot.duration,
                        )
                    } else {
                        let r = SPRING_TACTILE.run(slot.start_at, slot.duration);
                        (r, SPRING_TACTILE.is_finished(slot.start_at, slot.duration))
                    };
                    if finished {
                        slot.cur = slot.to;
                        slot.running = false;
                    } else {
                        slot.cur = slot.from + (slot.to - slot.from) * raw;
                    }
                }
            }

            slot.x_offset.advance(now);
        }

        // 2. Mark removed tabs (or departed pane preview) as exiting, or
        //    reverse back to entering if re-added mid-collapse.
        for slot in &mut self.slots {
            if let Some(live) = effective_tabs.iter().find(|t| t.id == slot.id) {
                slot.title = live.title.clone().into();
                slot.kind = live.kind;
                if slot.exiting {
                    slot.exiting = false;
                    slot.from = slot.cur;
                    slot.to = 1.0;
                    slot.start_at = now;
                    slot.duration = enter_duration;
                    slot.running = animate;
                    if !animate {
                        slot.cur = 1.0;
                    }
                }
            } else if !slot.exiting {
                slot.exiting = true;
                slot.from = slot.cur;
                slot.to = 0.0;
                slot.start_at = now;
                slot.duration = exit_duration;
                slot.running = animate;
                if !animate {
                    slot.cur = 0.0;
                }
            }
        }

        // Snapshot each existing slot's actual flexbox X *before* reordering
        // (using live animated widths of all slots, including exiting ones).
        // Comparing this against post-reorder flexbox X isolates true discrete
        // reorder jumps from continuous enter/exit width animations so closing
        // or opening a tab never double-animates or kicks trailing tabs.
        let mut pre_reorder_x: HashMap<u64, f32> = HashMap::with_capacity(self.slots.len());
        {
            let mut cursor_x = 0.0_f32;
            for slot in &self.slots {
                pre_reorder_x.insert(slot.id, cursor_x);
                let (w, mr) = tab_slot_anim_metrics(slot);
                cursor_x += w + mr;
            }
        }

        // 3. Reconcile slot order to `effective_tabs` and insert new slots.
        let mut live_by_id: HashMap<u64, TabSlot> = HashMap::new();
        let mut exiting_slots: Vec<(usize, TabSlot)> = Vec::new();
        for (idx, slot) in self.slots.drain(..).enumerate() {
            if slot.exiting {
                exiting_slots.push((idx, slot));
            } else {
                live_by_id.insert(slot.id, slot);
            }
        }

        let mut next_slots: Vec<TabSlot> =
            Vec::with_capacity(effective_tabs.len() + exiting_slots.len());
        for tab in &effective_tabs {
            if let Some(existing) = live_by_id.remove(&tab.id) {
                next_slots.push(existing);
            } else {
                next_slots.push(TabSlot {
                    id: tab.id,
                    kind: tab.kind,
                    title: tab.title.clone().into(),
                    exiting: false,
                    from: if animate { 0.0 } else { 1.0 },
                    to: 1.0,
                    cur: if animate { 0.0 } else { 1.0 },
                    start_at: now,
                    duration: if animate {
                        enter_duration
                    } else {
                        Duration::ZERO
                    },
                    running: animate,
                    x_offset: MotionScalar::scalar(0.0),
                });
            }
        }

        for (old_idx, slot) in exiting_slots {
            let at = old_idx.min(next_slots.len());
            next_slots.insert(at, slot);
        }
        self.slots = next_slots;

        // 4. Prune tabs whose exit animation has finished.
        self.slots.retain(|slot| !(slot.exiting && !slot.running));

        // 5. Unified FLIP X-glide for every non-exiting slot whose actual
        //    flexbox X jumped discontinuously during Step 3 (tab reorder or
        //    pane-detach preview moving across siblings).
        let mut cursor_x = 0.0_f32;
        for slot in &mut self.slots {
            let new_x = cursor_x;
            let (w, mr) = tab_slot_anim_metrics(slot);
            cursor_x += w + mr;
            if slot.exiting {
                continue;
            }
            if let Some(&prev_x) = pre_reorder_x.get(&slot.id)
                && (prev_x - new_x).abs() > 0.5
            {
                let prev_visual_x = prev_x + slot.x_offset.value();
                let jump = prev_visual_x - new_x;
                if jump.abs() > 0.5 && animate && !flip_duration.is_zero() {
                    slot.x_offset
                        .start_from([jump], [0.0], flip_duration, EASE_FLUID, now, true);
                } else {
                    slot.x_offset.snap_value(0.0);
                }
            }
        }

        let display: Vec<(TabSlot, bool)> = self
            .slots
            .iter()
            .cloned()
            .map(|slot| {
                let is_ph = !slot.exiting && placeholder_id == Some(slot.id);
                (slot, is_ph)
            })
            .collect();
        let animating = self
            .slots
            .iter()
            .any(|s| s.running || s.x_offset.is_running());
        (display, animating)
    }
}

/// Shared tab-bar drag/drop context cloned into the titlebar backdrop, Home
/// tab, scroll viewport, and every tab slot.
#[derive(Clone)]
struct TabBarDropCtx {
    handle: Entity<CrabportApp>,
    strip_state: Entity<AnimatedTabStripState>,
    drag_preview: Entity<Option<TabBarDragPreview>>,
    scroll_bounds: Rc<Cell<Bounds<Pixels>>>,
    scroll_handle: ScrollHandle,
    slot_widths: Rc<Vec<(u64, f32)>>,
    view_id: EntityId,
}

impl TabBarDropCtx {
    fn insert_index_for(&self, drag: &SessionDrag, window_x: Pixels) -> usize {
        let bounds = self.scroll_bounds.get();
        let content_x =
            f32::from(window_x - bounds.origin.x) - f32::from(self.scroll_handle.offset().x);
        compute_tab_insert_index(&self.slot_widths, drag.exclude_tab_id(), content_x)
    }

    fn update_drag(&self, drag: &SessionDrag, window_x: Pixels, cx: &mut App) {
        let insert_index = self.insert_index_for(drag, window_x);
        let next = Some(TabBarDragPreview {
            drag: drag.clone(),
            insert_index,
        });
        let changed = self.drag_preview.update(cx, |cur, _| {
            if *cur != next {
                *cur = next;
                true
            } else {
                false
            }
        });
        if changed {
            cx.notify(self.view_id);
        }
    }

    fn commit_drop(&self, drag: &SessionDrag, fallback_x: Pixels, cx: &mut App) {
        let preview = self.drag_preview.update(cx, |cur, _| cur.take());
        let insert_index = match preview {
            Some(p) if p.drag.source == drag.source => p.insert_index,
            _ => self.insert_index_for(drag, fallback_x),
        };
        match drag.source {
            SessionDragSource::Tab { tab_id, .. } => {
                self.handle.update(cx, |app, cx| {
                    app.reorder_tab(tab_id, insert_index, cx);
                });
            }
            SessionDragSource::Pane { tab_id, pane_id } => {
                let preview_id = drag.slot_id();
                self.strip_state.update(cx, |s, _| {
                    s.pending_detach_handoff = Some((preview_id, insert_index));
                });
                self.handle.update(cx, |app, cx| {
                    app.detach_pane_to_tab_at(tab_id, pane_id, Some(insert_index), cx);
                });
            }
        }
        cx.notify(self.view_id);
    }
}

/// Wire unified [`SessionDrag`] move & drop handlers onto any interactive
/// tab-bar element.
fn attach_tabbar_drop_handlers<E: StatefulInteractiveElement>(
    el: E,
    drop_ctx: &TabBarDropCtx,
) -> E {
    let ctx_move = drop_ctx.clone();
    let ctx_drop = drop_ctx.clone();
    el.on_drag_move::<SessionDrag>(move |event: &DragMoveEvent<SessionDrag>, _w, cx| {
        let drag = event.drag(cx).clone();
        ctx_move.update_drag(&drag, event.event.position.x, cx);
    })
    .on_drop::<SessionDrag>(move |drag, window, cx| {
        ctx_drop.commit_drop(drag, window.mouse_position().x, cx);
    })
}

fn render_animated_tab_slot(
    slot: &TabSlot,
    is_active: bool,
    is_drag_placeholder: bool,
    tab_os_icon: Option<&'static str>,
    handle: &Entity<CrabportApp>,
    on_close: &Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
    drop_ctx: &TabBarDropCtx,
    drag_gate: &Rc<Cell<Option<Point<Pixels>>>>,
) -> impl IntoElement + use<> {
    let base_w = tab_base_width(slot.kind);
    let p_clamped = slot.cur.clamp(0.0, 1.0);
    let (anim_w, anim_mr) = tab_slot_anim_metrics(slot);
    let y_offset = (1.0 - p_clamped) * 3.0;
    let x_offset = slot.x_offset.value();
    let is_synthetic_pane = (slot.id & DETACH_PREVIEW_ID_BIT) != 0;

    let tab_icon = match slot.kind {
        TabKind::Home => "icons/house.svg",
        TabKind::Sftp => "icons/folder.svg",
        TabKind::Terminal => "icons/square-terminal.svg",
    };

    let tab_id = slot.id;
    let wrapper_id = ElementId::Name(format!("tab-wrapper-{tab_id}").into());
    let inactive_border = ((bg_tab_bar() & 0x00FF_FFFF) << 8) | 0x00;

    let inner: AnyElement = if is_synthetic_pane {
        let accent = input_border_focused();
        div()
            .id(ElementId::Name(format!("tab-detach-{tab_id}").into()))
            .flex()
            .items_center()
            .w(px(base_w))
            .h_8()
            .px_2p5()
            .gap_1p5()
            .rounded(RADIUS_MD)
            .bg(rgba((accent << 8) | 0x24))
            .border_1()
            .border_color(rgba((accent << 8) | 0xCC))
            .child(
                svg()
                    .path(tab_icon)
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(rgb(accent)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(text_primary()))
                    .truncate()
                    .child(slot.title.clone()),
            )
            .into_any_element()
    } else {
        let mut btn = Button::new(ElementId::Name(format!("tab-{tab_id}").into()))
            .tab()
            .selected(is_active)
            .icon(tab_icon)
            .icon_size(px(14.0))
            .bg_selected(surface_active())
            .child(slot.title.clone())
            .h_8()
            .w(px(base_w));
        if let Some(os_path) = tab_os_icon {
            btn = btn.color_icon(os_path);
        }
        let mut btn = btn
            .border_1()
            .border_color(if is_drag_placeholder {
                input_border_focused()
            } else if is_active {
                input_border_hover()
            } else {
                inactive_border
            })
            .when(is_active, |b| b.font_weight(FontWeight::MEDIUM))
            .px_2p5()
            .text_xs();

        if !slot.exiting {
            let h2 = handle.clone();
            btn = btn.on_click(move |_e, _w, cx| {
                h2.update(cx, |app, _| {
                    app.activate_tab(tab_id);
                });
            });
            if slot.kind != TabKind::Home && slot.kind != TabKind::Sftp {
                let on_close = on_close.clone();
                btn = btn.on_close(move |w, cx| {
                    on_close(tab_id, w, cx);
                });
            }
        }

        let drag_id = ElementId::Name(format!("tab-drag-{tab_id}").into());
        let mut chip = div().id(drag_id).flex().items_center().child(btn);

        if !slot.exiting && slot.kind != TabKind::Home {
            let drag_val = SessionDrag::tab(tab_id, slot.kind, slot.title.clone());
            let gate_down = drag_gate.clone();
            chip = chip
                .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _w, _cx| {
                    gate_down.set(Some(event.position));
                })
                .on_drag(drag_val, |v, _offset, _w, cx| cx.new(|_| v.clone()));
        }

        if !slot.exiting && slot.kind == TabKind::Terminal {
            let handle_for_menu = handle.clone();
            chip = chip.on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _w, cx| {
                let pos = event.position;
                handle_for_menu.update(cx, |app, cx| {
                    app.show_tab_context_menu(tab_id, pos, cx);
                });
                cx.stop_propagation();
            });
        }
        chip.into_any_element()
    };

    let scroll_handle = drop_ctx.scroll_handle.clone();
    let view_id = drop_ctx.view_id;
    let display_opacity = if is_drag_placeholder && !is_synthetic_pane {
        p_clamped * 0.34
    } else {
        p_clamped
    };

    // Outer wrapper uses `.occlude()` so ONLY the rendered tab chip blocks
    // the full-width titlebar drag backdrop beneath it (`WM_NCHITTEST` returns
    // `HTCLIENT` over tabs and `HTCAPTION` everywhere else). Because `.occlude()`
    // also stops hit-testing before `#tabbar-scroll`, we forward wheel deltas
    // into `scroll_handle` and attach tab-bar drag/drop handlers directly here.
    let wrapper = div()
        .id(wrapper_id)
        .relative()
        .left(px(x_offset))
        .top(px(y_offset))
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(px(anim_w))
        .mr(px(anim_mr))
        .overflow_hidden()
        .opacity(display_opacity)
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll(move |event: &ScrollEvent, window, cx| {
            handle_tabbar_wheel_scroll(&scroll_handle, view_id, event, window, cx);
        })
        .child(inner);

    attach_tabbar_drop_handlers(wrapper, drop_ctx)
}

/// Render the pinned Home tab chip on the far left of the tab bar.
fn render_home_tab_chip(
    tab: &Tab,
    is_active: bool,
    handle: &Entity<CrabportApp>,
    drop_ctx: &TabBarDropCtx,
) -> impl IntoElement {
    let h2 = handle.clone();
    let tab_id = tab.id;
    let wrapper_id = ElementId::Name(format!("tab-wrapper-{}", tab.id).into());
    let inactive_border = ((bg_tab_bar() & 0x00FF_FFFF) << 8) | 0x00;
    let btn = Button::new(ElementId::Name(format!("tab-{}", tab.id).into()))
        .tab()
        .selected(is_active)
        .icon("icons/house.svg")
        .bg_selected(surface_active())
        .child(tab.title.clone())
        .h_8()
        .w_full()
        .border_1()
        .border_color(if is_active {
            input_border_hover()
        } else {
            inactive_border
        })
        .when(is_active, |b| b.font_weight(FontWeight::MEDIUM))
        .px_2p5()
        .text_xs()
        .on_click(move |_e, _w, cx| {
            h2.update(cx, |app, _| {
                app.activate_tab(tab_id);
            });
        });

    let wrapper = div()
        .id(wrapper_id)
        .relative()
        .flex()
        .items_center()
        .flex_shrink_0()
        .w(px(tab_base_width(TabKind::Home)))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(btn);

    attach_tabbar_drop_handlers(wrapper, drop_ctx)
}

#[derive(IntoElement)]
struct TabBarElement {
    handle: Entity<CrabportApp>,
    tabs: Vec<Tab>,
    active_tab_id: u64,
    on_close: Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
}

impl RenderOnce for TabBarElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = self.handle;
        let h = handle.clone();
        let active_tab_id = self.active_tab_id;
        let on_close = self.on_close;

        let strip_state = window.use_keyed_state(
            ElementId::Name("tabbar-animated-slots".into()),
            cx,
            |_, _| AnimatedTabStripState::default(),
        );
        let drag_preview_state = window.use_keyed_state(
            ElementId::Name("tabbar-drag-preview".into()),
            cx,
            |_, _| Option::<TabBarDragPreview>::None,
        );
        let scroll_handle = window
            .use_keyed_state(
                ElementId::Name("tabbar-scroll-handle".into()),
                cx,
                |_, _| ScrollHandle::default(),
            )
            .read(cx)
            .clone();
        let tabbar_bounds_cell = window
            .use_keyed_state(
                ElementId::Name("tabbar-bounds".into()),
                cx,
                |_, _| Rc::new(Cell::new(Bounds::<Pixels>::default())),
            )
            .read(cx)
            .clone();
        let scroll_bounds_cell = window
            .use_keyed_state(
                ElementId::Name("tabbar-scroll-bounds".into()),
                cx,
                |_, _| Rc::new(Cell::new(Bounds::<Pixels>::default())),
            )
            .read(cx)
            .clone();

        // Clear stale drag preview when no drag is active OR when the pointer
        // leaves the top tab bar (e.g. dragging a terminal tab downward into a
        // pane to split-merge it).
        let bar_bounds = tabbar_bounds_cell.get();
        let pointer_in_bar = f32::from(bar_bounds.size.width) > 1.0
            && bar_bounds.contains(&window.mouse_position());
        if (!cx.has_active_drag() || !pointer_in_bar) && drag_preview_state.read(cx).is_some() {
            drag_preview_state.update(cx, |s, _| *s = None);
        }
        let active_preview = drag_preview_state.read(cx).clone();

        let home_tab = self.tabs.iter().find(|t| t.kind == TabKind::Home).cloned();
        let scroll_tabs: Vec<Tab> = self
            .tabs
            .iter()
            .filter(|t| t.kind != TabKind::Home)
            .cloned()
            .collect();

        let now = Instant::now();
        let enter_dur = duration_moderate();
        let exit_dur = duration_base();
        let (display_slots, animating) = strip_state.update(cx, |s, _| {
            s.sync_and_step(
                &scroll_tabs,
                active_preview.as_ref(),
                now,
                enter_dur,
                exit_dur,
                TAB_REORDER_FLIP_DURATION,
            )
        });
        if animating {
            window.request_animation_frame();
        }

        let slot_widths: Rc<Vec<(u64, f32)>> = Rc::new(
            scroll_tabs
                .iter()
                .map(|t| (t.id, tab_base_width(t.kind)))
                .collect(),
        );
        let view_id = window.current_view();
        let drop_ctx = TabBarDropCtx {
            handle: handle.clone(),
            strip_state,
            drag_preview: drag_preview_state,
            scroll_bounds: scroll_bounds_cell.clone(),
            scroll_handle: scroll_handle.clone(),
            slot_widths,
            view_id,
        };

        let left_inset = if cfg!(target_os = "macos") {
            px(78.0)
        } else {
            px(0.0)
        };

        // Reserve only the platform window controls on Win/Linux (3 × 36px
        // buttons + 2 × 4px gaps + 4px left + 4px right = 124px). On macOS
        // leave 6px so the 32px pinned `+` button's center sits 22px from the
        // right edge, aligned with the bottom toolbar's rightmost button.
        let right_reserve = if HAS_CLIENT_CONTROLS {
            px(36.0 * 3.0 + 4.0 * 2.0 + 8.0)
        } else {
            px(6.0)
        };

        let tabs_content_w: f32 = display_slots
            .iter()
            .map(|(slot, _)| {
                let (w, mr) = tab_slot_anim_metrics(slot);
                w + mr
            })
            .sum();
        let scroll_viewport_w = f32::from(scroll_bounds_cell.get().size.width);
        let scroll_offset_x = f32::from(scroll_handle.offset().x);
        let add_layout = compute_add_button_layout(
            tabs_content_w,
            scroll_offset_x,
            scroll_viewport_w,
            ADD_TAB_BTN_SIZE,
        );

        let backdrop = attach_tabbar_drop_handlers(
            div()
                .id("tabbar-drag-backdrop")
                .absolute()
                .inset_0()
                .when(cfg!(not(target_os = "macos")), |el| {
                    el.window_control_area(WindowControlArea::Drag).occlude()
                })
                .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, window, _cx| {
                    crate::components::window_controls::start_window_move(window);
                })
                .on_mouse_up(MouseButton::Left, |event: &MouseUpEvent, window, _| {
                    if event.click_count == 2 {
                        crate::components::window_controls::toggle_maximize(window);
                    }
                }),
            &drop_ctx,
        );

        let drag_gate = window
            .use_keyed_state("tabbar-drag-gate", cx, |_, _| {
                Rc::new(Cell::new(Option::<Point<Pixels>>::None))
            })
            .read(cx)
            .clone();
        let drag_gate_paint = drag_gate.clone();

        let scroll_handle_for_strip = scroll_handle.clone();
        let scroll_strip = attach_tabbar_drop_handlers(
            div()
                .id("tabbar-scroll")
                .relative()
                .size_full()
                .flex()
                .items_center()
                .overflow_x_scroll()
                .overflow_y_hidden()
                .track_scroll(&scroll_handle)
                .on_scroll(move |event: &ScrollEvent, window, cx| {
                    handle_tabbar_wheel_scroll(
                        &scroll_handle_for_strip,
                        view_id,
                        event,
                        window,
                        cx,
                    );
                })
                .child(
                    canvas(
                        move |bounds, window, _cx| {
                            let prev_w = f32::from(scroll_bounds_cell.get().size.width);
                            scroll_bounds_cell.set(bounds);
                            let new_w = f32::from(bounds.size.width);
                            if (new_w - prev_w).abs() > 0.5 {
                                window.request_animation_frame();
                            }
                        },
                        move |_bounds, (), window, _cx| {
                            // Capture-phase drag gate: suppress GPUI's built-in 2px
                            // Bubble-phase `on_drag` trigger until the pointer moves
                            // at least `TAB_DRAG_THRESHOLD_PX` from the press point.
                            let gate_move = drag_gate_paint.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase, _window, cx| {
                                    if phase != DispatchPhase::Capture || cx.has_active_drag() {
                                        return;
                                    }
                                    if let Some(origin) = gate_move.get() {
                                        if exceeds_tab_drag_threshold(origin, event.position) {
                                            gate_move.set(None);
                                        } else {
                                            cx.stop_propagation();
                                        }
                                    }
                                },
                            );
                            let gate_up = drag_gate_paint.clone();
                            window.on_mouse_event(
                                move |event: &MouseUpEvent, phase, _window, _cx| {
                                    if phase == DispatchPhase::Capture
                                        && event.button == MouseButton::Left
                                    {
                                        gate_up.set(None);
                                    }
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
                .children(display_slots.into_iter().map(|(slot, is_drag_placeholder)| {
                    let is_active = !slot.exiting && slot.id == active_tab_id;
                    let is_synthetic_pane = (slot.id & DETACH_PREVIEW_ID_BIT) != 0;
                    let tab_os_icon = if slot.kind == TabKind::Terminal && !is_synthetic_pane {
                        handle
                            .read(cx)
                            .terminal_views
                            .get(&slot.id)
                            .and_then(|tv| tv.read(cx).detected_os_id())
                            .and_then(|id| crate::icons::os_icon(&id))
                    } else {
                        None
                    };
                    render_animated_tab_slot(
                        &slot,
                        is_active,
                        is_drag_placeholder,
                        tab_os_icon,
                        &handle,
                        &on_close,
                        &drop_ctx,
                        &drag_gate,
                    )
                }))
                // Explicit trailing spacer guarantees `#tabbar-scroll` can always
                // scroll far enough to clear the pinned `+` button completely.
                .child(div().w(px(ADD_TAB_BTN_SIZE)).h_px().flex_shrink_0()),
            &drop_ctx,
        );

        let bar_bg = bg_tab_bar();
        let show_overlap_chrome = add_layout.overlap_px > 0.5;
        let fade_opacity = (add_layout.overlap_px / ADD_TAB_FADE_WIDTH).clamp(0.0, 1.0);
        let fade_w = ADD_TAB_FADE_WIDTH.min(add_layout.x);
        let scroll_handle_for_add = scroll_handle.clone();

        let add_button_overlay = attach_tabbar_drop_handlers(
            div()
                .id("tabbar-add-overlay")
                .absolute()
                .top_0()
                .bottom_0()
                .left(px(add_layout.x))
                .w(px(ADD_TAB_BTN_SIZE))
                .flex()
                .items_center()
                .justify_center()
                .when(show_overlap_chrome, |el| el.bg(rgb(bar_bg)))
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(move |event: &ScrollEvent, window, cx| {
                    handle_tabbar_wheel_scroll(
                        &scroll_handle_for_add,
                        view_id,
                        event,
                        window,
                        cx,
                    );
                })
                .child(
                    Button::new("tab-add")
                        .tab()
                        .centered(true)
                        .child(
                            svg()
                                .path("icons/plus.svg")
                                .size_4()
                                .text_color(rgb(text_muted())),
                        )
                        .h(px(ADD_TAB_BTN_SIZE))
                        .w(px(ADD_TAB_BTN_SIZE))
                        .border_0()
                        .px_0()
                        .text_sm()
                        .occlude_mouse()
                        .on_click(move |_e, w, cx| {
                            h.update(cx, |app, cx| {
                                let cmd = app.app_ctx.command_palette.clone();
                                cmd.update(cx, |cmd, cx| {
                                    cmd.open(w, cx);
                                });
                                cx.notify();
                            });
                        }),
                ),
            &drop_ctx,
        );

        let scroll_region = div()
            .id("tabbar-scroll-region")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(scroll_strip)
            .when(show_overlap_chrome && fade_w > 0.5, |el| {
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
                        .left(px((add_layout.x - fade_w).max(0.0)))
                        .w(px(fade_w))
                        .opacity(fade_opacity)
                        .bg(fade_mask),
                )
            })
            .child(add_button_overlay);

        div()
            .id("tabbar")
            .w_full()
            .h_11()
            .flex_shrink_0()
            .bg(bg_tab_bar_rgba())
            .border_b_1()
            .border_color(border_rgba())
            .relative()
            .child(
                canvas(
                    move |bounds, _window, _cx| {
                        tabbar_bounds_cell.set(bounds);
                    },
                    |_bounds, (), _window, _cx| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(backdrop)
            .child(
                div()
                    .id("tabbar-strip")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(left_inset)
                    .right(right_reserve)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .py_1()
                    .pl_1()
                    .when(cfg!(not(target_os = "macos")), |el| {
                        el.child(
                            div()
                                .id("tabbar-brand-logo")
                                .h_full()
                                .pl_2()
                                .pr_1p5()
                                .flex()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    img("app-icon.png")
                                        .size(px(20.0))
                                        .rounded(px(5.0))
                                        .flex_shrink_0(),
                                ),
                        )
                    })
                    .when_some(home_tab, |el, tab| {
                        let is_active = tab.id == active_tab_id;
                        el.child(render_home_tab_chip(&tab, is_active, &handle, &drop_ctx))
                            .child(
                                div()
                                    .w_px()
                                    .h(px(16.0))
                                    .mx_0p5()
                                    .flex_shrink_0()
                                    .bg(rgb(border())),
                            )
                    })
                    .child(scroll_region),
            )
            .when(HAS_CLIENT_CONTROLS, |el| {
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .gap_1()
                        .pl_1()
                        .pr_1()
                        .py_1()
                        .bg(rgb(bar_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_up(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(WindowControls::new("main")),
                )
            })
    }
}

pub fn render_tab_bar(
    handle: &Entity<CrabportApp>,
    tabs: &[Tab],
    active_tab_id: u64,
    on_close: Rc<dyn Fn(u64, &mut Window, &mut App) + 'static>,
) -> impl IntoElement {
    TabBarElement {
        handle: handle.clone(),
        tabs: tabs.to_vec(),
        active_tab_id,
        on_close,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tab(id: u64, kind: TabKind) -> Tab {
        Tab {
            id,
            title: format!("Tab-{id}"),
            kind,
            is_remote: false,
        }
    }

    #[core::prelude::v1::test]
    fn compute_tab_insert_index_uses_static_midpoints() {
        let widths = [(1, 168.0), (2, 168.0), (3, 168.0)];

        assert_eq!(compute_tab_insert_index(&widths, None, -10.0), 0);
        assert_eq!(compute_tab_insert_index(&widths, None, 80.0), 0);
        assert_eq!(compute_tab_insert_index(&widths, None, 90.0), 1);
        assert_eq!(compute_tab_insert_index(&widths, None, 260.0), 2);
        assert_eq!(compute_tab_insert_index(&widths, None, 500.0), 3);

        assert_eq!(compute_tab_insert_index(&widths, Some(1), 50.0), 0);
        assert_eq!(compute_tab_insert_index(&widths, Some(1), 100.0), 1);
        assert_eq!(compute_tab_insert_index(&widths, Some(1), 300.0), 2);
    }

    #[core::prelude::v1::test]
    fn unified_flip_glide_animates_both_tab_reorder_and_pane_detach() {
        let mut state = AnimatedTabStripState::default();
        let tabs = vec![mk_tab(1, TabKind::Terminal), mk_tab(2, TabKind::Terminal)];
        // Place test timestamps in the past so `SPRING_TACTILE.run(start_at, ...)`
        // sees positive wall-clock elapsed time when settling the preview slot.
        let t0 = Instant::now() - Duration::from_secs(2);
        let dur = Duration::from_millis(200);

        let (_, anim) = state.sync_and_step(&tabs, None, t0, dur, dur, dur);
        assert!(!anim);

        // 1) Tab reorder: drag tab 1 past tab 2 -> tab 2 glides left (+172 -> 0).
        let reorder = TabBarDragPreview {
            drag: SessionDrag::tab(1, TabKind::Terminal, "Tab-1"),
            insert_index: 1,
        };
        let (d, anim) = state.sync_and_step(&tabs, Some(&reorder), t0, dur, dur, dur);
        assert!(anim);
        let tab2 = d.iter().find(|(s, _)| s.id == 2).unwrap().0.x_offset.value();
        assert!((tab2 - 172.0).abs() < 1e-3);

        // Settle back to steady.
        let t1 = t0 + Duration::from_millis(300);
        let _ = state.sync_and_step(&tabs, None, t1, dur, dur, dur);
        let t2 = t1 + Duration::from_millis(300);
        let _ = state.sync_and_step(&tabs, None, t2, dur, dur, dur);

        // 2) Pane detach enters on the right (index 2 -> x = 344px), then moves
        //    to the left (index 0 -> x = 0px): the synthetic pane slot itself
        //    runs the exact same FLIP X-glide (+344 -> 0) and hands off cleanly
        //    to the newly detached real tab id on drop.
        let pane_drag = SessionDrag::pane(1, 99, "host-a");
        let preview_id = pane_drag.slot_id();
        let right = TabBarDragPreview {
            drag: pane_drag.clone(),
            insert_index: 2,
        };
        let _ = state.sync_and_step(&tabs, Some(&right), t2, dur, dur, dur);

        let left = TabBarDragPreview {
            drag: pane_drag,
            insert_index: 0,
        };
        let t3 = t2 + Duration::from_millis(16);
        let (d_left, anim_left) = state.sync_and_step(&tabs, Some(&left), t3, dur, dur, dur);
        assert!(anim_left);
        let px_off = d_left
            .iter()
            .find(|(s, _)| s.id == preview_id)
            .unwrap()
            .0
            .x_offset
            .value();
        assert!((px_off - 344.0).abs() < 1e-3);

        // Latch + finish glide, then verify seamless drop handoff to real tab id 42.
        let t4 = t3 + Duration::from_millis(16);
        let _ = state.sync_and_step(&tabs, Some(&left), t4, dur, dur, dur);
        let t5 = t4 + Duration::from_millis(250);
        let _ = state.sync_and_step(&tabs, Some(&left), t5, dur, dur, dur);

        state.pending_detach_handoff = Some((preview_id, 0));
        let tabs_after = vec![
            mk_tab(42, TabKind::Terminal),
            mk_tab(1, TabKind::Terminal),
            mk_tab(2, TabKind::Terminal),
        ];
        let (d_after, _) = state.sync_and_step(&tabs_after, None, t5, dur, dur, dur);
        let real_slot = &d_after.iter().find(|(s, _)| s.id == 42).unwrap().0;
        assert!(
            (real_slot.cur - 1.0).abs() < 1e-3,
            "handoff tab must stay at full width without re-entering from 0"
        );
        assert!(
            !d_after.iter().any(|(s, _)| s.id == preview_id),
            "synthetic preview slot must be rekeyed cleanly"
        );
    }

    #[core::prelude::v1::test]
    fn tab_drag_threshold_filters_small_click_jitter() {
        let origin = point(px(100.0), px(20.0));
        assert!(!exceeds_tab_drag_threshold(
            origin,
            point(px(102.0), px(21.0))
        ));
        assert!(!exceeds_tab_drag_threshold(
            origin,
            point(px(104.0), px(24.0))
        ));
        assert!(exceeds_tab_drag_threshold(
            origin,
            point(px(106.0), px(20.0))
        ));
        assert!(exceeds_tab_drag_threshold(
            origin,
            point(px(100.0), px(26.5))
        ));
    }

    #[core::prelude::v1::test]
    fn add_button_hugs_rightmost_tab_and_pins_on_overflow() {
        let viewport_w = 500.0;
        let btn = ADD_TAB_BTN_SIZE; // 32.0 -> max_x = 468.0

        // 0 scroll tabs: sits directly at the start of the scroll region.
        let empty = compute_add_button_layout(0.0, 0.0, viewport_w, btn);
        assert_eq!(empty.x, 0.0);
        assert!(!empty.pinned);
        assert_eq!(empty.overlap_px, 0.0);

        // Unpinned tabs: hugs the rightmost tab's animated width + gap.
        let hugging = compute_add_button_layout(276.0, 0.0, viewport_w, btn);
        assert!((hugging.x - 276.0).abs() < 1e-3);
        assert!(!hugging.pinned);
        assert_eq!(hugging.overlap_px, 0.0);

        // Stale negative scroll offset after closing tabs must not pull `+` left.
        let stale_scroll = compute_add_button_layout(276.0, -120.0, viewport_w, btn);
        assert!((stale_scroll.x - 276.0).abs() < 1e-3);
        assert!(!stale_scroll.pinned);
        assert_eq!(stale_scroll.overlap_px, 0.0);

        // Overflowing tabs at scroll=0: pins at right edge with positive overlap.
        let overflow = compute_add_button_layout(620.0, 0.0, viewport_w, btn);
        assert!((overflow.x - 468.0).abs() < 1e-3);
        assert!(overflow.pinned);
        assert!((overflow.overlap_px - 152.0).abs() < 1e-3);

        // Overflowing tabs scrolled partially right: stays pinned, overlap shrinks.
        let mid_scroll = compute_add_button_layout(620.0, -100.0, viewport_w, btn);
        assert!((mid_scroll.x - 468.0).abs() < 1e-3);
        assert!(mid_scroll.pinned);
        assert!((mid_scroll.overlap_px - 52.0).abs() < 1e-3);

        // Scrolled all the way to the right: stays pinned, zero tab overlap behind `+`.
        let end_scroll = compute_add_button_layout(620.0, -152.0, viewport_w, btn);
        assert!((end_scroll.x - 468.0).abs() < 1e-3);
        assert!(end_scroll.pinned);
        assert!(end_scroll.overlap_px.abs() < 1e-3);
    }

    #[core::prelude::v1::test]
    fn closing_middle_tab_does_not_kick_trailing_tabs_with_flip_offset() {
        let mut state = AnimatedTabStripState::default();
        let tabs = vec![
            mk_tab(1, TabKind::Sftp),
            mk_tab(2, TabKind::Terminal),
            mk_tab(3, TabKind::Terminal),
        ];
        let t0 = Instant::now() - Duration::from_secs(1);
        let dur = Duration::from_millis(200);

        let _ = state.sync_and_step(&tabs, None, t0, dur, dur, dur);

        // Close middle tab 2: trailing tab 3 already slides left via tab 2's
        // shrinking width and must NOT receive a spurious +172px FLIP offset.
        let after_close = vec![mk_tab(1, TabKind::Sftp), mk_tab(3, TabKind::Terminal)];
        for step_ms in [0u64, 16, 80, 160, 250] {
            let t = t0 + Duration::from_millis(step_ms);
            let (display, _) = state.sync_and_step(&after_close, None, t, dur, dur, dur);
            let tab3 = &display.iter().find(|(s, _)| s.id == 3).unwrap().0;
            assert!(
                tab3.x_offset.value().abs() < 1e-3,
                "trailing tab 3 jumped with x_offset={} at +{step_ms}ms",
                tab3.x_offset.value()
            );
        }
    }
}
