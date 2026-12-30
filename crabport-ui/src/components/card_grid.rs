//! Responsive 2D card grid with max-width capping, 2D row-aware FLIP
//! rearrangement animations, and drag-to-group live previews.
//!
//! Used by all three Home collection views (Sessions / Tunnels / Snippets)
//! via [`crate::views::collection::render_grouped_list`].
//!
//! ## Layout rules
//! - While a section needs multiple rows (`max_fit_cols < max_section_cards`),
//!   cards evenly fill the available width in `[card_min_width, card_max_width]`.
//! - Once the viewport is wide enough to render all cards of the largest
//!   visible section on a single row (`max_fit_cols >= max_section_cards`),
//!   virtual column count stops growing so cards widen smoothly to
//!   `card_max_width` and stay locked at `card_max_width` as the window keeps
//!   widening (never shrinking back down due to trailing spacers).
//!
//! ## 2D FLIP & Drag-to-Group
//! - Mirrors [`crate::layouts::tabbar`]'s unified FLIP slot pipeline, extended
//!   from 1D horizontal glide to 2D `(dx, dy)` via [`MotionTrack<2>`] so cards
//!   gliding across row boundaries animate smoothly along diagonal trajectories
//!   while row-count height changes ease in lockstep.
//! - Hovering any section tracks the pointer's 2D grid cell `(col, row)` to
//!   position the live preview slot right under the cursor (so every drag
//!   position triggers immediate visual preview and rearrangement).
//! - Dragging a card onto the virtual **Favorites** section keeps/restores the
//!   card at its original slot with animation (since favoriting is additive)
//!   while simultaneously previewing it in Favorites.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::presence::{Presence, PresencePhase};
use gpui_animation::transition::Transition;
use gpui_animation::{MotionScalar, MotionTrack};

use crate::color::*;
use crate::components::list_row::{SPRING_GROUP_POP, mono_font, scaled_stagger};
use crate::motion::{
    EASE_FLUID, RADIUS_LG, RADIUS_MD, RADIUS_SM, duration_drawer, duration_slower,
};

/// Horizontal and vertical gap between cards in the Home grid (`gap_x_3` / `mb_3`).
pub(crate) const CARD_GRID_GAP: f32 = 12.0;

/// Top padding above each card grid (`pt_1`).
const CARD_GRID_TOP_PAD: f32 = 4.0;

/// Reserved drop-zone height beneath an empty expanded group header while a
/// card drag is active, so users have a generous target area instead of aiming
/// narrowly at the 28px group title.
const EMPTY_GROUP_DROP_HEIGHT: f32 = 72.0;

/// Baseline duration for cards gliding across columns and rows during drag
/// preview or column-count reflow (matches `TAB_REORDER_FLIP_DURATION`).
const CARD_FLIP_DURATION: Duration = Duration::from_millis(240);

/// Minimum pointer travel (logical px) before a left-press on a card promotes
/// into a drag gesture, filtering out click/double-click micro-jitter.
const CARD_DRAG_THRESHOLD_PX: f32 = 6.0;

#[inline]
fn exceeds_card_drag_threshold(origin: Point<Pixels>, current: Point<Pixels>) -> bool {
    let dx = f32::from(current.x - origin.x);
    let dy = f32::from(current.y - origin.y);
    dx * dx + dy * dy >= CARD_DRAG_THRESHOLD_PX * CARD_DRAG_THRESHOLD_PX
}

// ---------------------------------------------------------------------------
// Responsive grid metrics (max-width capping when viewport fits all cards)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CardGridMetrics {
    pub cols: usize,
    pub card_width: f32,
}

/// Compute column count and steady-state card width for a collection page.
///
/// Once the viewport can fit every card of the largest visible section on a
/// single row (`max_fit_cols >= max_section_cards`), `cols` stops increasing,
/// so cards smoothly reach `max_w` and remain at `max_w` as the page continues
/// to widen instead of shrinking to accommodate virtual empty columns.
pub(crate) fn compute_card_grid_metrics(
    container_width: f32,
    min_w: f32,
    max_w: f32,
    gap: f32,
    max_section_cards: usize,
) -> CardGridMetrics {
    if container_width <= 0.0 || max_section_cards == 0 {
        return CardGridMetrics {
            cols: 1,
            card_width: min_w.min(max_w),
        };
    }

    let max_fit_cols =
        (((container_width + gap) / (min_w + gap)).floor() as isize).max(1) as usize;
    let cols = max_fit_cols.min(max_section_cards).max(1);

    let total_gap = gap * (cols.saturating_sub(1) as f32);
    let raw_w = ((container_width - total_gap) / cols as f32).max(1.0);
    let card_width = if container_width < min_w {
        container_width
    } else {
        raw_w.clamp(min_w, max_w)
    };
    CardGridMetrics { cols, card_width }
}

/// Compute the 0-based 2D insertion index (`0..=other_count`) for a pointer
/// located at `(local_x, local_y)` relative to a card grid's content origin.
///
/// Maps directly to steady-state grid cells `(col, row)` so the preview slot
/// stays fixed-point stable under the pointer with zero jitter/oscillation
/// while sibling cards glide across columns and rows around it.
pub(crate) fn compute_grid_insert_index(
    local_x: f32,
    local_y: f32,
    cols: usize,
    card_w: f32,
    card_h: f32,
    gap: f32,
    other_count: usize,
) -> usize {
    if other_count == 0 {
        return 0;
    }
    let cols = cols.max(1);
    let stride_x = (card_w + gap).max(1.0);
    let stride_y = (card_h + gap).max(1.0);
    let col = if local_x <= 0.0 {
        0
    } else {
        ((local_x / stride_x).floor() as usize).min(cols - 1)
    };
    let max_row = other_count / cols;
    let row = if local_y <= 0.0 {
        0
    } else {
        ((local_y / stride_y).floor() as usize).min(max_row)
    };
    (row * cols + col).min(other_count)
}

/// Exact number of zero-height trailing flex spacers needed so a partial last
/// row aligns with `cols` columns without ever adding extra virtual columns
/// beyond `cols`.
pub(crate) fn trailing_spacer_count(item_count: usize, cols: usize) -> usize {
    if item_count == 0 || cols <= 1 {
        return 0;
    }
    let rem = item_count % cols;
    if rem == 0 { 0 } else { cols - rem }
}

fn card_grid_spacers(count: usize, min_w: f32, max_w: f32) -> impl Iterator<Item = Div> {
    (0..count).map(move |_| {
        div()
            .flex_1()
            .min_w(px(min_w))
            .max_w(px(max_w))
            .h_0()
    })
}

// ---------------------------------------------------------------------------
// Drag payload & rich card visual (used for both floating ghost & live preview)
// ---------------------------------------------------------------------------

/// Visual snapshot of a Home card (Session / Tunnel / Snippet) rendered both
/// as the floating drag card under the cursor and as the in-grid drop preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardDragVisual {
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    pub mono_line: SharedString,
    pub footer_line: Option<SharedString>,
    pub icon: &'static str,
    pub accent_color: u32,
    pub status_badge: Option<(u32, SharedString)>,
}

/// Active drag payload carried through GPUI's drag-and-drop system for Home
/// cards. Renders as the actual lifted card rather than a plain title chip.
#[derive(Clone, Debug)]
pub struct CardDragPayload {
    pub id_prefix: &'static str,
    pub item_id: i64,
    pub origin_index: usize,
    pub source_group_id: Option<i64>,
    pub is_favorite: bool,
    pub is_favorite_copy: bool,
    pub card_width: f32,
    pub visual: CardDragVisual,
}

impl CardDragPayload {
    /// The section this drag originated from.
    pub(crate) fn origin_target(&self) -> CardDropTarget {
        if self.is_favorite_copy {
            CardDropTarget::Favorites
        } else {
            match self.source_group_id {
                Some(gid) => CardDropTarget::Group(gid),
                None => CardDropTarget::Ungrouped,
            }
        }
    }

    /// The item's real (non-virtual) home section: Ungrouped or a real group.
    pub(crate) fn home_target(&self) -> CardDropTarget {
        match self.source_group_id {
            Some(gid) => CardDropTarget::Group(gid),
            None => CardDropTarget::Ungrouped,
        }
    }
}

fn render_card_visual_body(visual: &CardDragVisual, is_preview: bool) -> Vec<AnyElement> {
    let accent = visual.accent_color;
    let icon_tile_size = if visual.subtitle.is_some() {
        px(32.0)
    } else {
        px(28.0)
    };
    let icon_size = if visual.subtitle.is_some() {
        px(16.0)
    } else {
        px(14.0)
    };

    let title_block: AnyElement = if let Some(ref subtitle) = visual.subtitle {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_0p5()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(text_primary()))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(visual.title.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(accent))
                    .opacity(0.85)
                    .child(subtitle.clone()),
            )
            .into_any_element()
    } else {
        div()
            .flex_1()
            .min_w_0()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(text_primary()))
            .whitespace_nowrap()
            .overflow_hidden()
            .text_ellipsis()
            .child(visual.title.clone())
            .into_any_element()
    };

    let header_row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .w_full()
        .min_w_0()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .size(icon_tile_size)
                .rounded(RADIUS_MD)
                .bg(rgba((accent << 8) | 0x18))
                .border_1()
                .border_color(rgba((accent << 8) | 0x38))
                .child(
                    svg()
                        .path(visual.icon)
                        .size(icon_size)
                        .text_color(rgb(accent)),
                ),
        )
        .child(title_block)
        .when_some(visual.status_badge.clone(), |el, (dot_color, label)| {
            el.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .flex_shrink_0()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(rgb(bg_base()))
                    .border_1()
                    .border_color(rgb(border()))
                    .child(div().size_1p5().rounded_full().bg(rgb(dot_color)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .child(label),
                    ),
            )
        })
        .into_any_element();

    let mono_row = div()
        .w_full()
        .px_2()
        .py_1()
        .rounded(RADIUS_SM)
        .bg(if is_preview {
            rgba((bg_base() << 8) | 0x99)
        } else {
            rgb(bg_base()).into()
        })
        .border_1()
        .border_color(rgb(border()))
        .font_family(mono_font())
        .text_xs()
        .text_color(rgb(text_muted()))
        .whitespace_nowrap()
        .overflow_hidden()
        .text_ellipsis()
        .child(visual.mono_line.clone())
        .into_any_element();

    let mut children = vec![header_row, mono_row];
    if let Some(ref footer) = visual.footer_line {
        children.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(
                    svg()
                        .path("icons/server.svg")
                        .size_3()
                        .flex_shrink_0()
                        .text_color(rgb(text_muted())),
                )
                .child(
                    div()
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .text_ellipsis()
                        .child(footer.clone()),
                )
                .into_any_element(),
        );
    }
    children
}

impl Render for CardDragPayload {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let accent = self.visual.accent_color;
        div()
            .w(px(self.card_width.max(200.0)))
            .flex()
            .flex_col()
            .gap_2p5()
            .p_3()
            .rounded(RADIUS_LG)
            .bg(rgb(surface_active()))
            .border_1()
            .border_color(rgba((accent << 8) | 0xCC))
            .shadow_lg()
            .opacity(0.95)
            .children(render_card_visual_body(&self.visual, false))
    }
}

/// Render an in-grid live preview placeholder matching the dragged card's
/// dimensions and content with a translucent accent treatment (mirrors
/// `tabbar.rs`'s synthetic drop preview chip).
fn render_preview_card(visual: &CardDragVisual) -> AnyElement {
    let accent = input_border_focused();
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .p_3()
        .rounded(RADIUS_LG)
        .bg(rgba((accent << 8) | 0x1A))
        .border_1()
        .border_color(rgba((accent << 8) | 0xBB))
        .children(render_card_visual_body(visual, true))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Drag target & effective section slot resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum CardDropTarget {
    Ungrouped,
    Favorites,
    Group(i64),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ActiveDropHover {
    pub target: CardDropTarget,
    pub insert_index: usize,
}

#[derive(Clone, Debug)]
struct CardDragPreview {
    payload: CardDragPayload,
    hover: Option<ActiveDropHover>,
}

/// What a single section should display for each slot on the current frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SlotKind {
    /// Normal live card rendered at full opacity.
    Real,
    /// Dimmed placeholder of the dragged card sitting in its hovered slot.
    DimmedOrigin,
    /// Synthetic live preview card inserted into a new target section.
    PreviewInsert,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ResolvedSlot {
    pub item_id: i64,
    pub kind: SlotKind,
}

/// Compute the effective ordered slots for `section` given its resting
/// `item_id` slice and any active drag `(payload, hover)`.
///
/// Key semantics:
/// - Hovering another real group / Ungrouped **vacates** the card from its
///   original section (`home_target`) and inserts a `PreviewInsert` slot into
///   the hovered target section right at `hover.insert_index` (tracking the
///   pointer's 2D cell in real time).
/// - Hovering **Favorites** **restores** the card as `SlotKind::Real` at its
///   original resting position in `home_target` while simultaneously placing a
///   preview slot at `hover.insert_index` inside Favorites.
/// - Hovering the card's own original section places `SlotKind::DimmedOrigin`
///   at `hover.insert_index`, giving smooth 2D live preview reordering within
///   the same section too.
pub(crate) fn resolve_section_slots(
    section: CardDropTarget,
    resting_ids: &[i64],
    drag: Option<(&CardDragPayload, Option<ActiveDropHover>)>,
) -> Vec<ResolvedSlot> {
    let Some((payload, hover)) = drag else {
        return resting_ids
            .iter()
            .map(|&item_id| ResolvedSlot {
                item_id,
                kind: SlotKind::Real,
            })
            .collect();
    };

    let home = payload.home_target();
    let item_id = payload.item_id;
    let target = hover.map(|h| h.target);
    let insert_idx = hover.map(|h| h.insert_index).unwrap_or(0);

    match section {
        CardDropTarget::Favorites => {
            if target == Some(CardDropTarget::Favorites) {
                let already_fav = resting_ids.contains(&item_id);
                let mut out: Vec<ResolvedSlot> = resting_ids
                    .iter()
                    .filter(|&&id| id != item_id)
                    .map(|&id| ResolvedSlot {
                        item_id: id,
                        kind: SlotKind::Real,
                    })
                    .collect();
                let at = insert_idx.min(out.len());
                out.insert(
                    at,
                    ResolvedSlot {
                        item_id,
                        kind: if already_fav {
                            SlotKind::DimmedOrigin
                        } else {
                            SlotKind::PreviewInsert
                        },
                    },
                );
                out
            } else {
                resting_ids
                    .iter()
                    .map(|&id| ResolvedSlot {
                        item_id: id,
                        kind: SlotKind::Real,
                    })
                    .collect()
            }
        }
        CardDropTarget::Ungrouped | CardDropTarget::Group(_) => {
            if section == home {
                // This is the dragged card's original (real) section.
                match target {
                    // Hovering Favorites: restore the card cleanly as a real
                    // card at its original position so it animates back in!
                    Some(CardDropTarget::Favorites) => resting_ids
                        .iter()
                        .map(|&id| ResolvedSlot {
                            item_id: id,
                            kind: SlotKind::Real,
                        })
                        .collect(),
                    // Hovering its own section: preview at cursor's 2D cell.
                    Some(t) if t == home => {
                        let mut out: Vec<ResolvedSlot> = resting_ids
                            .iter()
                            .filter(|&&id| id != item_id)
                            .map(|&id| ResolvedSlot {
                                item_id: id,
                                kind: SlotKind::Real,
                            })
                            .collect();
                        let at = insert_idx.min(out.len());
                        out.insert(
                            at,
                            ResolvedSlot {
                                item_id,
                                kind: SlotKind::DimmedOrigin,
                            },
                        );
                        out
                    }
                    // Dragged away (over another group, Ungrouped, or outside
                    // the list): vacate its original slot so siblings 2D-FLIP
                    // reflow to close the gap (including across rows).
                    _ => resting_ids
                        .iter()
                        .filter(|&&id| id != item_id)
                        .map(|&id| ResolvedSlot {
                            item_id: id,
                            kind: SlotKind::Real,
                        })
                        .collect(),
                }
            } else {
                // Some other real group or Ungrouped section.
                let mut out: Vec<ResolvedSlot> = resting_ids
                    .iter()
                    .filter(|&&id| id != item_id)
                    .map(|&id| ResolvedSlot {
                        item_id: id,
                        kind: SlotKind::Real,
                    })
                    .collect();

                if target == Some(section) {
                    let at = insert_idx.min(out.len());
                    out.insert(
                        at,
                        ResolvedSlot {
                            item_id,
                            kind: SlotKind::PreviewInsert,
                        },
                    );
                }
                out
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2D FLIP Grid State Machine (mirrors AnimatedTabStripState in 2D)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct CardFlipSlot {
    pub item_id: i64,
    pub kind: SlotKind,
    pub enter_cur: f32,
    enter_from: f32,
    enter_started_at: Instant,
    enter_running: bool,
    /// 2D FLIP glide offset `[dx, dy]` relative to the slot's current steady
    /// grid cell `(col * stride_x, row * stride_y)`.
    pub offset: MotionTrack<2>,
}

pub(crate) struct SectionGridFlipState {
    initialized: bool,
    slots: Vec<CardFlipSlot>,
    /// Previous frame's steady-state `(slot_index, cols, x, y)` per item_id.
    last_layout: HashMap<i64, (usize, usize, f32, f32)>,
    last_rows: usize,
    last_steady_height: f32,
    height_track: MotionScalar,
    measured_card_h: Rc<Cell<f32>>,
    grid_bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl Default for SectionGridFlipState {
    fn default() -> Self {
        Self {
            initialized: false,
            slots: Vec::new(),
            last_layout: HashMap::new(),
            last_rows: 0,
            last_steady_height: 0.0,
            height_track: MotionScalar::scalar(0.0),
            measured_card_h: Rc::new(Cell::new(0.0)),
            grid_bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }
}

impl SectionGridFlipState {
    /// Reconcile this section's resolved slots through the 2D FLIP + enter +
    /// row-height animation pipeline.
    ///
    /// Returns `(slots, animated_height_override, needs_next_frame)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_and_step(
        &mut self,
        resolved: &[ResolvedSlot],
        cols: usize,
        card_w: f32,
        fallback_card_h: f32,
        gap: f32,
        empty_drop_height: f32,
        has_measured_width: bool,
        suppress_enter: bool,
        retrigger_restore_id: Option<i64>,
        now: Instant,
        flip_duration: Duration,
    ) -> (Vec<CardFlipSlot>, Option<f32>, bool) {
        let cols = cols.max(1);
        let measured_h = self.measured_card_h.get();
        let card_h = if measured_h > 10.0 {
            measured_h
        } else {
            fallback_card_h
        };
        let stride_x = card_w + gap;
        let stride_y = card_h + gap;
        let row_count = if resolved.is_empty() {
            0
        } else {
            resolved.len().div_ceil(cols)
        };
        let steady_h = if row_count == 0 {
            empty_drop_height
        } else {
            row_count as f32 * stride_y + CARD_GRID_TOP_PAD
        };

        // Wait until the container width has been measured at least once before
        // locking in initial layout coordinates (prevents a spurious mount FLIP).
        if !self.initialized {
            self.slots = resolved
                .iter()
                .map(|r| CardFlipSlot {
                    item_id: r.item_id,
                    kind: r.kind,
                    enter_cur: 1.0,
                    enter_from: 1.0,
                    enter_started_at: now,
                    enter_running: false,
                    offset: MotionTrack::new([0.0, 0.0]),
                })
                .collect();
            if has_measured_width {
                self.initialized = true;
                self.last_layout.clear();
                for (idx, slot) in self.slots.iter().enumerate() {
                    let col = idx % cols;
                    let row = idx / cols;
                    self.last_layout.insert(
                        slot.item_id,
                        (idx, cols, col as f32 * stride_x, row as f32 * stride_y),
                    );
                }
                self.last_rows = row_count;
                self.last_steady_height = steady_h;
                self.height_track.snap_value(steady_h);
            }
            return (self.slots.clone(), None, false);
        }

        // 1. Advance existing enter springs, 2D FLIP offsets, and height track
        //    first so mid-flight retargeting captures exact live visual coords.
        for slot in &mut self.slots {
            if slot.enter_running {
                if SPRING_GROUP_POP.is_finished(slot.enter_started_at, Duration::ZERO) {
                    slot.enter_cur = 1.0;
                    slot.enter_running = false;
                } else {
                    let p = SPRING_GROUP_POP.run(slot.enter_started_at, Duration::ZERO);
                    slot.enter_cur = slot.enter_from + (1.0 - slot.enter_from) * p;
                }
            }
            slot.offset.advance(now);
        }
        self.height_track.advance(now);

        // 2. Reconcile slot list to `resolved`.
        let mut prev_by_id: HashMap<i64, CardFlipSlot> = self
            .slots
            .drain(..)
            .map(|s| (s.item_id, s))
            .collect();

        let mut next_slots: Vec<CardFlipSlot> = Vec::with_capacity(resolved.len());
        for r in resolved {
            if let Some(mut existing) = prev_by_id.remove(&r.item_id) {
                // If this card transitioned directly from dimmed-origin back to
                // real (dragging straight from its home section onto Favorites),
                // play a crisp restore pop so the user clearly sees it animate
                // back into place.
                let restored_from_dim = retrigger_restore_id == Some(r.item_id)
                    && existing.kind == SlotKind::DimmedOrigin
                    && r.kind == SlotKind::Real;
                if restored_from_dim {
                    existing.enter_from = 0.34;
                    existing.enter_cur = 0.34;
                    existing.enter_started_at = now;
                    existing.enter_running = true;
                }
                existing.kind = r.kind;
                next_slots.push(existing);
            } else {
                let animate_enter = !suppress_enter;
                next_slots.push(CardFlipSlot {
                    item_id: r.item_id,
                    kind: r.kind,
                    enter_cur: if animate_enter { 0.0 } else { 1.0 },
                    enter_from: if animate_enter { 0.0 } else { 1.0 },
                    enter_started_at: now,
                    enter_running: animate_enter,
                    offset: MotionTrack::new([0.0, 0.0]),
                });
            }
        }
        self.slots = next_slots;

        // 3. 2D FLIP glide (both horizontal same-row and diagonal cross-row!).
        let mut new_layout: HashMap<i64, (usize, usize, f32, f32)> =
            HashMap::with_capacity(self.slots.len());
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let new_x = col as f32 * stride_x;
            let new_y = row as f32 * stride_y;

            if let Some(&(prev_idx, prev_cols, prev_x, prev_y)) =
                self.last_layout.get(&slot.item_id)
            {
                let cell_changed = prev_idx != idx || prev_cols != cols;
                if cell_changed {
                    let [cur_dx, cur_dy] = slot.offset.current();
                    let prev_visual_x = prev_x + cur_dx;
                    let prev_visual_y = prev_y + cur_dy;
                    let jump_x = prev_visual_x - new_x;
                    let jump_y = prev_visual_y - new_y;
                    if (jump_x.abs() > 0.5 || jump_y.abs() > 0.5) && !flip_duration.is_zero() {
                        slot.offset.start_from(
                            [jump_x, jump_y],
                            [0.0, 0.0],
                            flip_duration,
                            EASE_FLUID,
                            now,
                            true,
                        );
                    } else {
                        slot.offset.snap([0.0, 0.0]);
                    }
                }
            }
            new_layout.insert(slot.item_id, (idx, cols, new_x, new_y));
        }
        self.last_layout = new_layout;

        // 4. Smooth row-count / empty-drop-zone height transition so sections
        //    below glide smoothly when a drag preview or reflow changes height.
        let height_changed =
            row_count != self.last_rows || (steady_h - self.last_steady_height).abs() > 1.0;
        if height_changed && !suppress_enter && !flip_duration.is_zero() {
            let from_h = if self.height_track.is_running() {
                self.height_track.value()
            } else {
                self.last_steady_height
            };
            self.height_track
                .start_from([from_h], [steady_h], flip_duration, EASE_FLUID, now, true);
        } else if !self.height_track.is_running() {
            self.height_track.snap_value(steady_h);
        }
        self.last_rows = row_count;
        self.last_steady_height = steady_h;

        let height_override = self
            .height_track
            .is_running()
            .then(|| self.height_track.value().max(0.0));
        let animating = self.height_track.is_running()
            || self
                .slots
                .iter()
                .any(|s| s.enter_running || s.offset.is_running());

        (self.slots.clone(), height_override, animating)
    }
}

// ---------------------------------------------------------------------------
// Public AnimatedGroupList API (used by views::collection)
// ---------------------------------------------------------------------------

/// One card item carried into [`AnimatedGroupList`].
pub struct AnimatedCardItem {
    pub item_id: i64,
    pub source_group_id: Option<i64>,
    pub is_favorite: bool,
    pub is_favorite_copy: bool,
    pub drag_visual: CardDragVisual,
    pub element: AnyElement,
}

/// One collapsible section (header + rows) rendered inside [`AnimatedGroupList`].
pub struct GroupSectionSpec {
    pub group_id: i64,
    pub expanded: bool,
    pub compact_gap: bool,
    /// When `true` (Tunnels view), hide empty groups while idle; still reveal
    /// them during an active drag so cards can be dropped into them.
    pub hide_when_empty: bool,
    pub header: AnyElement,
    pub rows: Vec<AnimatedCardItem>,
}

/// Callbacks wired by [`crate::views::collection::render_grouped_list`] to
/// persist drag-and-drop group & favorite updates.
#[derive(Clone)]
pub struct CardDragCallbacks {
    pub on_set_group: Rc<dyn Fn(i64, Option<i64>, &mut App)>,
    pub on_set_favorite: Rc<dyn Fn(i64, bool, &mut App)>,
}

// ---------------------------------------------------------------------------
// Drop context & section-scoped hit-tested handlers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CardDropCtx {
    id_prefix: &'static str,
    drag_preview: Entity<Option<CardDragPreview>>,
    drag_gate: Rc<Cell<Option<Point<Pixels>>>>,
    callbacks: CardDragCallbacks,
    view_id: EntityId,
    cols: usize,
    card_width: f32,
    fallback_card_h: f32,
}

#[derive(Clone)]
struct SectionGridHitInfo {
    grid_bounds: Rc<Cell<Bounds<Pixels>>>,
    card_height: Rc<Cell<f32>>,
    resting_ids: Rc<Vec<i64>>,
}

impl SectionGridHitInfo {
    fn insert_index_for(
        &self,
        payload: &CardDragPayload,
        pos: Point<Pixels>,
        cols: usize,
        card_w: f32,
        fallback_card_h: f32,
    ) -> usize {
        let other_count = self
            .resting_ids
            .iter()
            .filter(|&&id| id != payload.item_id)
            .count();
        if other_count == 0 {
            return 0;
        }
        let bounds = self.grid_bounds.get();
        if f32::from(bounds.size.width) <= 1.0 {
            return 0;
        }
        let measured_h = self.card_height.get();
        let card_h = if measured_h > 10.0 {
            measured_h
        } else {
            fallback_card_h
        };
        let local_x = f32::from(pos.x - bounds.origin.x);
        let local_y = f32::from(pos.y - bounds.origin.y) - CARD_GRID_TOP_PAD;
        compute_grid_insert_index(
            local_x,
            local_y,
            cols,
            card_w,
            card_h,
            CARD_GRID_GAP,
            other_count,
        )
    }
}

impl CardDropCtx {
    fn set_hover(
        &self,
        payload: &CardDragPayload,
        target: CardDropTarget,
        insert_index: usize,
        cx: &mut App,
    ) {
        if payload.id_prefix != self.id_prefix {
            return;
        }
        let next_hover = Some(ActiveDropHover {
            target,
            insert_index,
        });
        let changed = self.drag_preview.update(cx, |cur, _| {
            let already_same = cur
                .as_ref()
                .is_some_and(|p| p.payload.item_id == payload.item_id && p.hover == next_hover);
            if already_same {
                false
            } else {
                *cur = Some(CardDragPreview {
                    payload: payload.clone(),
                    hover: next_hover,
                });
                true
            }
        });
        if changed {
            cx.notify(self.view_id);
        }
    }

    fn commit_drop(&self, payload: &CardDragPayload, target: CardDropTarget, cx: &mut App) {
        if payload.id_prefix != self.id_prefix {
            return;
        }
        self.drag_preview.update(cx, |cur, _| {
            *cur = None;
        });
        match target {
            CardDropTarget::Ungrouped => {
                if payload.source_group_id.is_some() {
                    (self.callbacks.on_set_group)(payload.item_id, None, cx);
                }
            }
            CardDropTarget::Group(gid) => {
                if payload.source_group_id != Some(gid) {
                    (self.callbacks.on_set_group)(payload.item_id, Some(gid), cx);
                }
            }
            CardDropTarget::Favorites => {
                if !payload.is_favorite {
                    (self.callbacks.on_set_favorite)(payload.item_id, true, cx);
                }
            }
        }
        cx.notify(self.view_id);
    }
}

/// Wire section-level drag-move & drop handlers.
///
/// Crucially checks `event.bounds.contains(&event.event.position)` because GPUI
/// broadcasts `on_drag_move` to every mounted listener regardless of hit-test
/// bounds — without this guard, the last section in the DOM would always steal
/// the drag target immediately on frame 0.
fn attach_section_drop_handlers<E: StatefulInteractiveElement>(
    el: E,
    target: CardDropTarget,
    hit_info: SectionGridHitInfo,
    ctx: &CardDropCtx,
) -> E {
    let ctx_move = ctx.clone();
    let ctx_drop = ctx.clone();
    el.on_drag_move::<CardDragPayload>(move |event: &DragMoveEvent<CardDragPayload>, _w, cx| {
        if !event.bounds.contains(&event.event.position) {
            return;
        }
        let payload = event.drag(cx).clone();
        let insert_idx = hit_info.insert_index_for(
            &payload,
            event.event.position,
            ctx_move.cols,
            ctx_move.card_width,
            ctx_move.fallback_card_h,
        );
        ctx_move.set_hover(&payload, target, insert_idx, cx);
    })
    .on_drop::<CardDragPayload>(move |payload, _w, cx| {
        ctx_drop.commit_drop(payload, target, cx);
    })
}

/// Render one draggable, 2D-FLIP-animated card slot inside a grid.
#[allow(clippy::too_many_arguments)]
fn render_grid_card_slot(
    slot: &CardFlipSlot,
    section: CardDropTarget,
    origin_index: usize,
    item: Option<AnimatedCardItem>,
    drag_visual: Option<&CardDragVisual>,
    min_w: f32,
    max_w: f32,
    drop_ctx: &CardDropCtx,
    measure_height_into: Option<Rc<Cell<f32>>>,
) -> AnyElement {
    let [flip_dx, flip_dy] = slot.offset.current();
    let enter_p = slot.enter_cur;
    let enter_slide_y = if slot.enter_running {
        (1.0 - enter_p) * -10.0
    } else {
        0.0
    };

    let (inner_el, opacity): (AnyElement, f32) = match slot.kind {
        SlotKind::PreviewInsert => {
            let preview_el = drag_visual
                .map(render_preview_card)
                .unwrap_or_else(|| div().into_any_element());
            (preview_el, enter_p.clamp(0.0, 1.0))
        }
        SlotKind::DimmedOrigin | SlotKind::Real => {
            let Some(item) = item else {
                return div().into_any_element();
            };
            let is_dimmed = slot.kind == SlotKind::DimmedOrigin;
            let payload = CardDragPayload {
                id_prefix: drop_ctx.id_prefix,
                item_id: item.item_id,
                origin_index,
                source_group_id: item.source_group_id,
                is_favorite: item.is_favorite,
                is_favorite_copy: item.is_favorite_copy,
                card_width: drop_ctx.card_width,
                visual: item.drag_visual,
            };
            let drag_id = ElementId::Name(
                format!(
                    "{}-card-drag-{}{}",
                    drop_ctx.id_prefix,
                    item.item_id,
                    if item.is_favorite_copy { "-fav" } else { "" }
                )
                .into(),
            );
            let drag_gate = drop_ctx.drag_gate.clone();
            let drag_preview = drop_ctx.drag_preview.clone();
            let view_id = drop_ctx.view_id;

            let card_wrap = div()
                .id(drag_id)
                .relative()
                .w_full()
                .rounded(RADIUS_LG)
                .on_mouse_down(MouseButton::Left, move |event: &MouseDownEvent, _w, _cx| {
                    if event.click_count == 1 {
                        drag_gate.set(Some(event.position));
                    } else {
                        drag_gate.set(None);
                    }
                })
                .on_drag(payload, move |p, _offset, _w, cx| {
                    let initial = Some(CardDragPreview {
                        payload: p.clone(),
                        hover: Some(ActiveDropHover {
                            target: p.origin_target(),
                            insert_index: p.origin_index,
                        }),
                    });
                    drag_preview.update(cx, |cur, _| {
                        *cur = initial;
                    });
                    cx.notify(view_id);
                    cx.new(|_| p.clone())
                })
                .child(item.element)
                .when(is_dimmed, |d| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(RADIUS_LG)
                            .border_1()
                            .border_color(rgb(input_border_focused())),
                    )
                })
                .into_any_element();

            let base_opacity = enter_p.clamp(0.0, 1.0);
            let final_opacity = if is_dimmed {
                base_opacity * 0.34
            } else {
                base_opacity
            };
            (card_wrap, final_opacity)
        }
    };

    let slot_id = ElementId::Name(
        format!(
            "{}-grid-slot-{:?}-{}",
            drop_ctx.id_prefix, section, slot.item_id
        )
        .into(),
    );

    let mut wrapper = div()
        .id(slot_id)
        .relative()
        .left(px(flip_dx))
        .top(px(flip_dy + enter_slide_y))
        .opacity(opacity)
        .flex_1()
        .min_w(px(min_w))
        .max_w(px(max_w))
        .mb_3()
        .child(inner_el);

    if let Some(h_cell) = measure_height_into {
        wrapper = wrapper.child(
            canvas(
                move |bounds, _window, _cx| {
                    let h = f32::from(bounds.size.height);
                    if h > 10.0 {
                        h_cell.set(h);
                    }
                },
                |_bounds, (), _window, _cx| {},
            )
            .absolute()
            .inset_0(),
        );
    }

    wrapper.into_any_element()
}

// ---------------------------------------------------------------------------
// Collapsible group body with 2D FLIP grid
// ---------------------------------------------------------------------------

struct GroupBodyHeight {
    measured: f32,
}

#[derive(IntoElement)]
struct CollapsibleCardGridBody {
    id: ElementId,
    section: CardDropTarget,
    expanded: bool,
    cols: usize,
    card_w: f32,
    card_min_width: f32,
    card_max_width: f32,
    fallback_card_h: f32,
    has_measured_width: bool,
    suppress_enter: bool,
    retrigger_restore_id: Option<i64>,
    drop_ctx: CardDropCtx,
    flip_state: Entity<SectionGridFlipState>,
    active_drag: Option<(CardDragPayload, Option<ActiveDropHover>)>,
    rows: Vec<AnimatedCardItem>,
}

impl RenderOnce for CollapsibleCardGridBody {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let duration = if self.expanded {
            duration_drawer()
        } else {
            duration_slower()
        };
        let sample = Presence::new(self.id.clone(), self.expanded, duration, EASE_FLUID)
            .sample(window, cx);

        let measure_key =
            ElementId::NamedChild(self.id.clone().into(), "__group_body_height".into());
        let height_state = window.use_keyed_state(measure_key, cx, |_, _| GroupBodyHeight {
            measured: 0.0,
        });

        let resting_ids: Vec<i64> = self.rows.iter().map(|r| r.item_id).collect();
        let origin_index_by_id: HashMap<i64, usize> = resting_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();
        let drag_ref = self.active_drag.as_ref().map(|(p, h)| (p, *h));
        let resolved = resolve_section_slots(self.section, &resting_ids, drag_ref);

        let show_empty_drop_zone =
            self.active_drag.is_some() && self.expanded && resolved.is_empty();
        let empty_drop_height = if show_empty_drop_zone {
            EMPTY_GROUP_DROP_HEIGHT
        } else {
            0.0
        };

        let now = Instant::now();
        let (slots, height_override, flip_animating, card_h_cell, grid_bounds_cell) =
            self.flip_state.update(cx, |state, _| {
                let h_cell = state.measured_card_h.clone();
                let bounds_cell = state.grid_bounds.clone();
                let (slots, h_ov, anim) = state.sync_and_step(
                    &resolved,
                    self.cols,
                    self.card_w,
                    self.fallback_card_h,
                    CARD_GRID_GAP,
                    empty_drop_height,
                    self.has_measured_width,
                    self.suppress_enter,
                    self.retrigger_restore_id,
                    now,
                    CARD_FLIP_DURATION,
                );
                (slots, h_ov, anim, h_cell, bounds_cell)
            });

        if flip_animating {
            window.request_animation_frame();
        }

        if !sample.is_mounted()
            || (slots.is_empty() && height_override.is_none() && !show_empty_drop_zone)
        {
            grid_bounds_cell.set(Bounds::default());
            return div().id(self.id).into_any_element();
        }

        let mut items_by_id: HashMap<i64, AnimatedCardItem> = self
            .rows
            .into_iter()
            .map(|item| (item.item_id, item))
            .collect();
        let drag_visual = self.active_drag.as_ref().map(|(p, _)| &p.visual);

        let min_w = self.card_min_width;
        let max_w = self.card_max_width;
        let spacer_count = trailing_spacer_count(slots.len(), self.cols);
        let section = self.section;
        let drop_ctx = self.drop_ctx;

        let mut rendered_slots: Vec<AnyElement> = Vec::with_capacity(slots.len());
        for (i, slot) in slots.iter().enumerate() {
            let item = items_by_id.remove(&slot.item_id);
            let origin_idx = origin_index_by_id.get(&slot.item_id).copied().unwrap_or(i);
            let measure = (i == 0).then(|| card_h_cell.clone());
            rendered_slots.push(render_grid_card_slot(
                slot,
                section,
                origin_idx,
                item,
                drag_visual,
                min_w,
                max_w,
                &drop_ctx,
                measure,
            ));
        }

        let probe_state = height_state.clone();
        let bounds_probe_cell = grid_bounds_cell.clone();
        let height_probe = canvas(
            move |bounds, _window, cx| {
                bounds_probe_cell.set(bounds);
                let h = f32::from(bounds.size.height);
                if h > 0.0 {
                    probe_state.update(cx, |s, _| {
                        s.measured = h;
                    });
                }
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let empty_drop_placeholder: Option<AnyElement> =
            (slots.is_empty() && show_empty_drop_zone).then(|| {
                let box_h = (EMPTY_GROUP_DROP_HEIGHT - CARD_GRID_TOP_PAD - 8.0).max(40.0);
                div()
                    .w_full()
                    .h(px(box_h))
                    .mb_2()
                    .rounded(RADIUS_LG)
                    .bg(rgba((surface_hover() << 8) | 0x55))
                    .border_1()
                    .border_color(rgba((border() << 8) | 0xAA))
                    .into_any_element()
            });

        // Fully expanded & settled: no `overflow_hidden` so 2D FLIP cards
        // gliding diagonally across rows are never clipped!
        if sample.phase == PresencePhase::Present {
            return div()
                .id(self.id)
                .relative()
                .w_full()
                .when_some(height_override, |d, h| d.h(px(h)))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_start()
                .gap_x_3()
                .pt_1()
                .child(height_probe)
                .when_some(empty_drop_placeholder, |el, ph| el.child(ph))
                .children(rendered_slots)
                .children(card_grid_spacers(spacer_count, min_w, max_w))
                .into_any_element();
        }

        // Collapse / expand animation: clip to interpolated height.
        let p = sample.progress;
        let measured = height_state.read(cx).measured;
        let target_h = (measured * p).max(0.0);
        let opacity = (p * 1.1 - 0.1).clamp(0.0, 1.0);
        let slide_y = (1.0 - p) * -8.0;

        div()
            .id(self.id)
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .h(px(target_h))
            .child(
                div()
                    .relative()
                    .top(px(slide_y))
                    .w_full()
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap_x_3()
                    .pt_1()
                    .opacity(opacity)
                    .child(height_probe)
                    .when_some(empty_drop_placeholder, |el, ph| el.child(ph))
                    .children(rendered_slots)
                    .children(card_grid_spacers(spacer_count, min_w, max_w)),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// AnimatedUngroupedDropStrip (smooth height + opacity reveal when empty)
// ---------------------------------------------------------------------------

#[derive(IntoElement)]
struct AnimatedUngroupedDropStrip {
    id: ElementId,
    present: bool,
    highlighted: bool,
    label: SharedString,
}

impl RenderOnce for AnimatedUngroupedDropStrip {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let duration = if self.present {
            duration_drawer()
        } else {
            duration_slower()
        };
        let sample = Presence::new(self.id.clone(), self.present, duration, EASE_FLUID)
            .sample(window, cx);
        if !sample.is_mounted() {
            return div().into_any_element();
        }

        const STRIP_H: f32 = 56.0;
        const STRIP_MB: f32 = 8.0;
        let p = sample.progress;
        let accent = input_border_focused();
        let highlighted = self.highlighted;

        let inner = div()
            .w_full()
            .h(px(STRIP_H))
            .px_3()
            .rounded(RADIUS_MD)
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap_2()
            .bg(if highlighted {
                rgba((accent << 8) | 0x1A)
            } else {
                rgba((surface_hover() << 8) | 0x99)
            })
            .border_1()
            .border_color(if highlighted {
                rgba((accent << 8) | 0xBB)
            } else {
                rgb(border()).into()
            })
            .child(
                svg()
                    .path("icons/folder.svg")
                    .size_3p5()
                    .text_color(rgb(if highlighted { accent } else { text_muted() })),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(if highlighted {
                        text_primary()
                    } else {
                        text_muted()
                    }))
                    .child(self.label),
            );

        if sample.phase == PresencePhase::Present {
            return div()
                .id(self.id)
                .w_full()
                .mb(px(STRIP_MB))
                .child(inner)
                .into_any_element();
        }

        let target_h = ((STRIP_H + STRIP_MB) * p).max(0.0);
        let opacity = (p * 1.15 - 0.1).clamp(0.0, 1.0);
        let slide_y = (1.0 - p) * -10.0;
        div()
            .id(self.id)
            .w_full()
            .overflow_hidden()
            .h(px(target_h))
            .child(
                div()
                    .relative()
                    .top(px(slide_y))
                    .opacity(opacity)
                    .flex_shrink_0()
                    .pb(px(STRIP_MB))
                    .child(inner),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// AnimatedGroupSection (preserves existing mount/pop/collapse choreography)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionEntranceMode {
    Idle,
    InitialMount,
    PopWithHeight,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntranceTrigger {
    None,
    InitialMount { delay_ms: u64 },
    PopWithHeight { delay_ms: u64 },
}

struct SectionAnimState {
    mode: SectionEntranceMode,
    started_at: Instant,
    measured_height: f32,
}

#[derive(IntoElement)]
struct AnimatedGroupSection {
    id: ElementId,
    section_target: CardDropTarget,
    hit_info: SectionGridHitInfo,
    drop_highlighted: bool,
    drop_ctx: CardDropCtx,
    present: bool,
    compact_gap: bool,
    trigger: EntranceTrigger,
    content: Option<(AnyElement, AnyElement)>,
}

impl RenderOnce for AnimatedGroupSection {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let presence_duration = if self.present {
            duration_drawer()
        } else {
            duration_slower()
        };
        let presence = Presence::new(
            ElementId::NamedChild(self.id.clone().into(), "__section_presence".into()),
            self.present,
            presence_duration,
            EASE_FLUID,
        )
        .sample(window, cx);

        let state_key = ElementId::NamedChild(self.id.clone().into(), "__section_anim".into());
        let trigger = self.trigger;
        let state = window.use_keyed_state(state_key, cx, |_, _| {
            let now = Instant::now();
            match trigger {
                EntranceTrigger::InitialMount { delay_ms } => SectionAnimState {
                    mode: SectionEntranceMode::InitialMount,
                    started_at: now + scaled_stagger(delay_ms),
                    measured_height: 0.0,
                },
                EntranceTrigger::PopWithHeight { delay_ms } => SectionAnimState {
                    mode: SectionEntranceMode::PopWithHeight,
                    started_at: now + scaled_stagger(delay_ms),
                    measured_height: 0.0,
                },
                EntranceTrigger::None => SectionAnimState {
                    mode: SectionEntranceMode::Idle,
                    started_at: now,
                    measured_height: 0.0,
                },
            }
        });

        if !presence.is_mounted() {
            state.update(cx, |s, _| {
                s.mode = SectionEntranceMode::Idle;
            });
            return div().into_any_element();
        }

        if presence.phase == PresencePhase::Exiting {
            let measured = state.update(cx, |s, _| {
                s.mode = SectionEntranceMode::Idle;
                s.measured_height
            });
            let p = presence.progress;
            let target_h = (measured * p).max(0.0);
            let opacity = (p * p).clamp(0.0, 1.0);
            let slide_y = (1.0 - p) * -6.0;
            return div()
                .id(self.id)
                .w_full()
                .flex()
                .flex_col()
                .overflow_hidden()
                .h(px(target_h))
                .when_some(self.content, |el, (header, body)| {
                    el.child(
                        div()
                            .relative()
                            .top(px(slide_y))
                            .w_full()
                            .flex()
                            .flex_col()
                            .flex_shrink_0()
                            .when_else(self.compact_gap, |d| d.gap_1(), |d| d.gap_2())
                            .pb_2()
                            .opacity(opacity)
                            .child(header)
                            .child(body),
                    )
                })
                .into_any_element();
        }

        let Some((header, body)) = self.content else {
            return div().into_any_element();
        };

        let (mode, started_at, measured_height) = state.update(cx, |s, _| {
            let now = Instant::now();
            match trigger {
                EntranceTrigger::InitialMount { delay_ms } => {
                    s.mode = SectionEntranceMode::InitialMount;
                    s.started_at = now + scaled_stagger(delay_ms);
                }
                EntranceTrigger::PopWithHeight { delay_ms } => {
                    s.mode = SectionEntranceMode::PopWithHeight;
                    s.started_at = now + scaled_stagger(delay_ms);
                }
                EntranceTrigger::None => {}
            }
            (s.mode, s.started_at, s.measured_height)
        });

        let probe_state = state.clone();
        let height_probe = canvas(
            move |bounds, _window, cx| {
                let h = f32::from(bounds.size.height);
                if h > 0.0 {
                    probe_state.update(cx, |s, _| {
                        s.measured_height = h;
                    });
                }
            },
            |_bounds, (), _window, _cx| {},
        )
        .absolute()
        .inset_0();

        let accent = input_border_focused();
        let drop_highlighted = self.drop_highlighted;
        let section_target = self.section_target;
        let hit_info = self.hit_info;
        let drop_ctx = self.drop_ctx;

        let make_inner = |header: AnyElement, body: AnyElement| {
            let header_wrap = div()
                .w_full()
                .rounded(RADIUS_MD)
                .border_1()
                .border_color(if drop_highlighted {
                    rgba((accent << 8) | 0x99)
                } else {
                    rgba(0x0000_0000)
                })
                .when(drop_highlighted, |d| d.bg(rgba((accent << 8) | 0x16)))
                .child(header);
            div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .when_else(self.compact_gap, |d| d.gap_1(), |d| d.gap_2())
                .pb_2()
                .child(height_probe)
                .child(header_wrap)
                .child(body)
        };

        match mode {
            SectionEntranceMode::InitialMount => {
                let finished = SPRING_GROUP_POP.is_finished(started_at, Duration::ZERO);
                if finished {
                    state.update(cx, |s, _| {
                        s.mode = SectionEntranceMode::Idle;
                    });
                    return attach_section_drop_handlers(
                        make_inner(header, body).id(self.id),
                        section_target,
                        hit_info,
                        &drop_ctx,
                    )
                    .into_any_element();
                }
                window.request_animation_frame();
                let spring_p = SPRING_GROUP_POP.run(started_at, Duration::ZERO);
                let opacity = spring_p.clamp(0.0, 1.0);
                let slide_y = (1.0 - spring_p) * 12.0;
                attach_section_drop_handlers(
                    make_inner(header, body)
                        .id(self.id)
                        .top(px(slide_y))
                        .opacity(opacity),
                    section_target,
                    hit_info,
                    &drop_ctx,
                )
                .into_any_element()
            }
            SectionEntranceMode::PopWithHeight => {
                let height_duration = duration_drawer();
                let (height_p, height_done) = if presence.phase == PresencePhase::Entering {
                    (presence.progress, false)
                } else {
                    (
                        EASE_FLUID.run(started_at, height_duration),
                        EASE_FLUID.is_finished(started_at, height_duration),
                    )
                };
                let spring_done = SPRING_GROUP_POP.is_finished(started_at, Duration::ZERO);
                if height_done && spring_done {
                    state.update(cx, |s, _| {
                        s.mode = SectionEntranceMode::Idle;
                    });
                    return attach_section_drop_handlers(
                        make_inner(header, body).id(self.id),
                        section_target,
                        hit_info,
                        &drop_ctx,
                    )
                    .into_any_element();
                }

                window.request_animation_frame();
                let spring_p = SPRING_GROUP_POP.run(started_at, Duration::ZERO);
                let opacity = (spring_p * 1.15 - 0.1).clamp(0.0, 1.0);
                let slide_y = (1.0 - spring_p) * -14.0;

                if height_done {
                    attach_section_drop_handlers(
                        make_inner(header, body)
                            .id(self.id)
                            .top(px(slide_y))
                            .opacity(opacity),
                        section_target,
                        hit_info,
                        &drop_ctx,
                    )
                    .into_any_element()
                } else {
                    let target_h = (measured_height * height_p).max(0.0);
                    attach_section_drop_handlers(
                        div()
                            .id(self.id)
                            .w_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .h(px(target_h))
                            .child(
                                make_inner(header, body)
                                    .flex_shrink_0()
                                    .top(px(slide_y))
                                    .opacity(opacity),
                            ),
                        section_target,
                        hit_info,
                        &drop_ctx,
                    )
                    .into_any_element()
                }
            }
            SectionEntranceMode::Idle => {
                if presence.phase == PresencePhase::Entering {
                    let target_h = (measured_height * presence.progress).max(0.0);
                    let opacity = (presence.progress * 1.15 - 0.1).clamp(0.0, 1.0);
                    return attach_section_drop_handlers(
                        div()
                            .id(self.id)
                            .w_full()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .h(px(target_h))
                            .child(make_inner(header, body).flex_shrink_0().opacity(opacity)),
                        section_target,
                        hit_info,
                        &drop_ctx,
                    )
                    .into_any_element();
                }
                attach_section_drop_handlers(
                    make_inner(header, body).id(self.id),
                    section_target,
                    hit_info,
                    &drop_ctx,
                )
                .into_any_element()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level AnimatedGroupList
// ---------------------------------------------------------------------------

struct ViewEntranceState {
    initialized: bool,
    seen_groups: HashSet<i64>,
    ungrouped_started_at: Instant,
    ungrouped_mount_active: bool,
    last_drag_target: Option<CardDropTarget>,
}

/// Animated container for a grouped Home card list (ungrouped cards + virtual
/// Favorites section + collapsible real group sections), with responsive
/// max-width capping, 2D row-aware FLIP animations, and drag-to-group preview.
#[derive(IntoElement)]
pub struct AnimatedGroupList {
    pub id_prefix: &'static str,
    pub favorites_group_id: i64,
    pub ungrouped_label: SharedString,
    pub card_min_width: f32,
    pub card_max_width: f32,
    pub fallback_card_height: f32,
    pub drag_callbacks: CardDragCallbacks,
    pub ungrouped: Vec<AnimatedCardItem>,
    pub favorites: GroupSectionSpec,
    pub groups: Vec<GroupSectionSpec>,
}

impl RenderOnce for AnimatedGroupList {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id_prefix = self.id_prefix;
        let state_key = ElementId::Name(format!("{id_prefix}-list-entrance").into());
        let state = window.use_keyed_state(state_key, cx, |_, _| ViewEntranceState {
            initialized: false,
            seen_groups: HashSet::new(),
            ungrouped_started_at: Instant::now(),
            ungrouped_mount_active: true,
            last_drag_target: None,
        });

        let drag_preview_state = window.use_keyed_state(
            ElementId::Name(format!("{id_prefix}-card-drag-preview").into()),
            cx,
            |_, _| Option::<CardDragPreview>::None,
        );
        let drag_gate = window
            .use_keyed_state(
                ElementId::Name(format!("{id_prefix}-card-drag-gate").into()),
                cx,
                |_, _| Rc::new(Cell::new(Option::<Point<Pixels>>::None)),
            )
            .read(cx)
            .clone();
        let list_bounds_cell = window
            .use_keyed_state(
                ElementId::Name(format!("{id_prefix}-list-bounds").into()),
                cx,
                |_, _| Rc::new(Cell::new(Bounds::<Pixels>::default())),
            )
            .read(cx)
            .clone();
        let container_width_state = window.use_keyed_state(
            ElementId::Name(format!("{id_prefix}-list-width").into()),
            cx,
            |_, _| 0.0_f32,
        );

        // Clear stale drag preview when no drag is active; clear hovered target
        // if pointer leaves the list viewport while still dragging.
        let list_bounds = list_bounds_cell.get();
        let pointer_in_list = f32::from(list_bounds.size.width) > 1.0
            && list_bounds.contains(&window.mouse_position());
        if !cx.has_active_drag() {
            if drag_preview_state.read(cx).is_some() {
                drag_preview_state.update(cx, |s, _| *s = None);
            }
        } else if !pointer_in_list
            && drag_preview_state
                .read(cx)
                .as_ref()
                .is_some_and(|p| p.hover.is_some())
        {
            drag_preview_state.update(cx, |s, _| {
                if let Some(p) = s.as_mut() {
                    p.hover = None;
                }
            });
        }

        let active_drag: Option<(CardDragPayload, Option<ActiveDropHover>)> = drag_preview_state
            .read(cx)
            .as_ref()
            .filter(|p| p.payload.id_prefix == id_prefix)
            .map(|p| (p.payload.clone(), p.hover));
        let drag_is_active = active_drag.is_some();
        let drag_target = active_drag.as_ref().and_then(|(_, h)| h.map(|x| x.target));

        // Detect transition into Favorites target so the card's original
        // section plays a restore animation even on a direct drag.
        let retrigger_restore_id: Option<i64> = {
            let prev_target = state.read(cx).last_drag_target;
            if drag_target == Some(CardDropTarget::Favorites)
                && prev_target != Some(CardDropTarget::Favorites)
            {
                active_drag.as_ref().map(|(p, _)| p.item_id)
            } else {
                None
            }
        };

        // Determine which sections are visible this frame so we compute the
        // exact maximum section card count for Requirement 1 max-width capping.
        let fav_present = !self.favorites.rows.is_empty()
            || active_drag
                .as_ref()
                .is_some_and(|(p, _)| !p.is_favorite_copy);

        let resting_ungrouped_ids: Rc<Vec<i64>> =
            Rc::new(self.ungrouped.iter().map(|r| r.item_id).collect());
        let drag_ref = active_drag.as_ref().map(|(p, h)| (p, *h));
        let resolved_ungrouped = resolve_section_slots(
            CardDropTarget::Ungrouped,
            &resting_ungrouped_ids,
            drag_ref,
        );

        let mut max_visible_section_cards: usize = resolved_ungrouped.len();
        if fav_present && self.favorites.expanded {
            let fav_ids: Vec<i64> = self.favorites.rows.iter().map(|r| r.item_id).collect();
            let fav_len =
                resolve_section_slots(CardDropTarget::Favorites, &fav_ids, drag_ref).len();
            max_visible_section_cards = max_visible_section_cards.max(fav_len);
        }
        for g in &self.groups {
            let group_visible = !g.hide_when_empty || !g.rows.is_empty() || drag_is_active;
            if group_visible && g.expanded {
                let g_ids: Vec<i64> = g.rows.iter().map(|r| r.item_id).collect();
                let g_len = resolve_section_slots(
                    CardDropTarget::Group(g.group_id),
                    &g_ids,
                    drag_ref,
                )
                .len();
                max_visible_section_cards = max_visible_section_cards.max(g_len);
            }
        }
        let max_visible_section_cards = max_visible_section_cards.max(1);

        let measured_width = *container_width_state.read(cx);
        let has_measured_width = measured_width > 1.0;
        let metrics = compute_card_grid_metrics(
            if has_measured_width {
                measured_width
            } else {
                self.card_max_width
            },
            self.card_min_width,
            self.card_max_width,
            CARD_GRID_GAP,
            max_visible_section_cards,
        );

        let view_id = window.current_view();
        let drop_ctx = CardDropCtx {
            id_prefix,
            drag_preview: drag_preview_state,
            drag_gate: drag_gate.clone(),
            callbacks: self.drag_callbacks,
            view_id,
            cols: metrics.cols,
            card_width: metrics.card_width,
            fallback_card_h: self.fallback_card_height,
        };

        // Track group appearances for section entrance choreography.
        let mut current_groups: HashSet<i64> = HashSet::with_capacity(self.groups.len() + 1);
        if fav_present {
            current_groups.insert(self.favorites_group_id);
        }
        for group in &self.groups {
            if !group.hide_when_empty || !group.rows.is_empty() || drag_is_active {
                current_groups.insert(group.group_id);
            }
        }

        let (was_initialized, newly_appeared_groups, ungrouped_anim) = state.update(cx, |s, _| {
            let was_init = s.initialized;
            let new_groups: HashSet<i64> = if was_init {
                current_groups
                    .iter()
                    .copied()
                    .filter(|gid| !s.seen_groups.contains(gid))
                    .collect()
            } else {
                HashSet::new()
            };

            s.initialized = true;
            s.seen_groups = current_groups;
            s.last_drag_target = drag_target;

            let ungrouped_p = if s.ungrouped_mount_active {
                if SPRING_GROUP_POP.is_finished(s.ungrouped_started_at, Duration::ZERO) {
                    s.ungrouped_mount_active = false;
                    None
                } else {
                    Some(SPRING_GROUP_POP.run(s.ungrouped_started_at, Duration::ZERO))
                }
            } else {
                None
            };

            (was_init, new_groups, ungrouped_p)
        });

        let card_min_width = self.card_min_width;
        let card_max_width = self.card_max_width;
        let fallback_card_h = self.fallback_card_height;

        // --- Ungrouped section (animated drop strip when empty + 2D FLIP grid) ---
        let ungrouped_flip_state = window.use_keyed_state(
            ElementId::Name(format!("{id_prefix}-ungrouped-grid-flip").into()),
            cx,
            |_, _| SectionGridFlipState::default(),
        );
        let now = Instant::now();
        let (
            ungrouped_slots,
            ungrouped_h_override,
            ungrouped_flip_anim,
            ungrouped_h_cell,
            ungrouped_bounds_cell,
        ) = ungrouped_flip_state.update(cx, |s, _| {
            let h_cell = s.measured_card_h.clone();
            let b_cell = s.grid_bounds.clone();
            let (slots, h_ov, anim) = s.sync_and_step(
                &resolved_ungrouped,
                metrics.cols,
                metrics.card_width,
                fallback_card_h,
                CARD_GRID_GAP,
                0.0,
                has_measured_width,
                !was_initialized,
                retrigger_restore_id,
                now,
                CARD_FLIP_DURATION,
            );
            (slots, h_ov, anim, h_cell, b_cell)
        });
        if ungrouped_flip_anim {
            window.request_animation_frame();
        }

        let ungrouped_origin_by_id: HashMap<i64, usize> = resting_ungrouped_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| (id, i))
            .collect();
        let ungrouped_hit_info = SectionGridHitInfo {
            grid_bounds: ungrouped_bounds_cell.clone(),
            card_height: ungrouped_h_cell.clone(),
            resting_ids: resting_ungrouped_ids.clone(),
        };

        // Show the smooth-expanding Ungrouped drop strip whenever a drag is
        // active and the resting Ungrouped list is empty (or temporarily
        // vacated to 0 slots), so the user always sees an animated drop target
        // at the top AND gets a live preview card right underneath when hovering!
        let show_ungrouped_drop_strip =
            drag_is_active && (resting_ungrouped_ids.is_empty() || ungrouped_slots.is_empty());
        let ungrouped_drop_highlighted = drag_target == Some(CardDropTarget::Ungrouped);

        let ungrouped_grid_el: Option<AnyElement> =
            if !ungrouped_slots.is_empty() || ungrouped_h_override.is_some() {
                let mut items_by_id: HashMap<i64, AnimatedCardItem> = self
                    .ungrouped
                    .into_iter()
                    .map(|item| (item.item_id, item))
                    .collect();
                let drag_visual = active_drag.as_ref().map(|(p, _)| &p.visual);
                let spacer_count = trailing_spacer_count(ungrouped_slots.len(), metrics.cols);

                let mut rendered_slots: Vec<AnyElement> =
                    Vec::with_capacity(ungrouped_slots.len());
                for (i, slot) in ungrouped_slots.iter().enumerate() {
                    let item = items_by_id.remove(&slot.item_id);
                    let origin_idx = ungrouped_origin_by_id
                        .get(&slot.item_id)
                        .copied()
                        .unwrap_or(i);
                    let measure = (i == 0).then(|| ungrouped_h_cell.clone());
                    rendered_slots.push(render_grid_card_slot(
                        slot,
                        CardDropTarget::Ungrouped,
                        origin_idx,
                        item,
                        drag_visual,
                        card_min_width,
                        card_max_width,
                        &drop_ctx,
                        measure,
                    ));
                }

                let bounds_probe_cell = ungrouped_bounds_cell.clone();
                let mut grid = div()
                    .id(ElementId::Name(format!("{id_prefix}-ungrouped-grid").into()))
                    .relative()
                    .w_full()
                    .when_some(ungrouped_h_override, |d, h| d.h(px(h)))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap_x_3()
                    .pt_1()
                    .pb_1()
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                bounds_probe_cell.set(bounds);
                            },
                            |_bounds, (), _window, _cx| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .children(rendered_slots)
                    .children(card_grid_spacers(spacer_count, card_min_width, card_max_width));

                if let Some(p) = ungrouped_anim {
                    window.request_animation_frame();
                    grid = grid
                        .top(px((1.0 - p) * 12.0))
                        .opacity(p.clamp(0.0, 1.0));
                }

                Some(grid.into_any_element())
            } else {
                ungrouped_bounds_cell.set(Bounds::default());
                None
            };

        let ungrouped_section = attach_section_drop_handlers(
            div()
                .id(ElementId::Name(
                    format!("{id_prefix}-ungrouped-section").into(),
                ))
                .w_full()
                .flex()
                .flex_col()
                .child(AnimatedUngroupedDropStrip {
                    id: ElementId::Name(format!("{id_prefix}-ungrouped-drop-strip").into()),
                    present: show_ungrouped_drop_strip,
                    highlighted: ungrouped_drop_highlighted,
                    label: self.ungrouped_label.clone(),
                })
                .when_some(ungrouped_grid_el, |el, grid| el.child(grid)),
            CardDropTarget::Ungrouped,
            ungrouped_hit_info,
            &drop_ctx,
        );

        let mut mount_stagger_idx: u64 = u64::from(!resting_ungrouped_ids.is_empty());
        let mut new_group_stagger_idx: u64 = 0;

        // --- Virtual Favorites section ---
        let fav_flip_state = window.use_keyed_state(
            ElementId::Name(
                format!("{id_prefix}-group-flip-{}", self.favorites.group_id).into(),
            ),
            cx,
            |_, _| SectionGridFlipState::default(),
        );
        let fav_hit_info = {
            let s = fav_flip_state.read(cx);
            SectionGridHitInfo {
                grid_bounds: s.grid_bounds.clone(),
                card_height: s.measured_card_h.clone(),
                resting_ids: Rc::new(self.favorites.rows.iter().map(|r| r.item_id).collect()),
            }
        };

        let fav_newly_appeared =
            fav_present && newly_appeared_groups.contains(&self.favorites_group_id);
        let fav_trigger = if !was_initialized && fav_present {
            let delay_ms = (mount_stagger_idx.min(4)) * 22;
            mount_stagger_idx += 1;
            EntranceTrigger::InitialMount { delay_ms }
        } else if fav_newly_appeared {
            let delay_ms = (new_group_stagger_idx.min(4)) * 32;
            new_group_stagger_idx += 1;
            EntranceTrigger::PopWithHeight { delay_ms }
        } else {
            EntranceTrigger::None
        };

        let fav_highlighted = drag_target == Some(CardDropTarget::Favorites)
            && active_drag
                .as_ref()
                .is_some_and(|(p, _)| !p.is_favorite_copy);
        let fav_content = {
            let spec = self.favorites;
            let body = CollapsibleCardGridBody {
                id: ElementId::Name(format!("{id_prefix}-group-body-{}", spec.group_id).into()),
                section: CardDropTarget::Favorites,
                expanded: spec.expanded,
                cols: metrics.cols,
                card_w: metrics.card_width,
                card_min_width,
                card_max_width,
                fallback_card_h,
                has_measured_width,
                suppress_enter: fav_newly_appeared || !was_initialized,
                retrigger_restore_id: None,
                drop_ctx: drop_ctx.clone(),
                flip_state: fav_flip_state,
                active_drag: active_drag.clone(),
                rows: spec.rows,
            }
            .into_any_element();
            Some((spec.header, body))
        };

        let favorites_section = AnimatedGroupSection {
            id: ElementId::Name(format!("{id_prefix}-section-{}", self.favorites_group_id).into()),
            section_target: CardDropTarget::Favorites,
            hit_info: fav_hit_info,
            drop_highlighted: fav_highlighted,
            drop_ctx: drop_ctx.clone(),
            present: fav_present,
            compact_gap: false,
            trigger: fav_trigger,
            content: fav_content,
        };

        // --- Real group sections ---
        let mut rendered_groups: Vec<AnyElement> = Vec::with_capacity(self.groups.len());
        for spec in self.groups {
            let group_present = !spec.hide_when_empty || !spec.rows.is_empty() || drag_is_active;
            let newly_appeared = group_present && newly_appeared_groups.contains(&spec.group_id);
            let trigger = if !was_initialized && group_present {
                let delay_ms = (mount_stagger_idx.min(4)) * 22;
                mount_stagger_idx += 1;
                EntranceTrigger::InitialMount { delay_ms }
            } else if newly_appeared {
                let delay_ms = (new_group_stagger_idx.min(4)) * 32;
                new_group_stagger_idx += 1;
                EntranceTrigger::PopWithHeight { delay_ms }
            } else {
                EntranceTrigger::None
            };

            let flip_state = window.use_keyed_state(
                ElementId::Name(format!("{id_prefix}-group-flip-{}", spec.group_id).into()),
                cx,
                |_, _| SectionGridFlipState::default(),
            );
            let hit_info = {
                let s = flip_state.read(cx);
                SectionGridHitInfo {
                    grid_bounds: s.grid_bounds.clone(),
                    card_height: s.measured_card_h.clone(),
                    resting_ids: Rc::new(spec.rows.iter().map(|r| r.item_id).collect()),
                }
            };

            let target = CardDropTarget::Group(spec.group_id);
            let is_highlighted = drag_target == Some(target)
                && active_drag
                    .as_ref()
                    .is_some_and(|(p, _)| p.source_group_id != Some(spec.group_id));

            let content = {
                let body = CollapsibleCardGridBody {
                    id: ElementId::Name(format!("{id_prefix}-group-body-{}", spec.group_id).into()),
                    section: target,
                    expanded: spec.expanded,
                    cols: metrics.cols,
                    card_w: metrics.card_width,
                    card_min_width,
                    card_max_width,
                    fallback_card_h,
                    has_measured_width,
                    suppress_enter: newly_appeared || !was_initialized,
                    retrigger_restore_id,
                    drop_ctx: drop_ctx.clone(),
                    flip_state,
                    active_drag: active_drag.clone(),
                    rows: spec.rows,
                }
                .into_any_element();
                Some((spec.header, body))
            };

            rendered_groups.push(
                AnimatedGroupSection {
                    id: ElementId::Name(format!("{id_prefix}-section-{}", spec.group_id).into()),
                    section_target: target,
                    hit_info,
                    drop_highlighted: is_highlighted,
                    drop_ctx: drop_ctx.clone(),
                    present: group_present,
                    compact_gap: spec.compact_gap,
                    trigger,
                    content,
                }
                .into_any_element(),
            );
        }

        // Probe container width (for responsive max-width capping + 2D FLIP
        // math) AND install the capture-phase 6px drag gate.
        let width_state_probe = container_width_state.clone();
        let drag_gate_paint = drag_gate.clone();
        let layout_and_gate_probe = canvas(
            move |bounds, window, cx| {
                list_bounds_cell.set(bounds);
                let w = f32::from(bounds.size.width);
                if w > 1.0 {
                    let prev = *width_state_probe.read(cx);
                    if (prev - w).abs() > 0.5 {
                        width_state_probe.update(cx, |cur, _| *cur = w);
                        window.request_animation_frame();
                    }
                }
            },
            move |_bounds, (), window, _cx| {
                let gate_move = drag_gate_paint.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture || cx.has_active_drag() {
                        return;
                    }
                    if let Some(origin) = gate_move.get() {
                        if exceeds_card_drag_threshold(origin, event.position) {
                            gate_move.set(None);
                        } else {
                            cx.stop_propagation();
                        }
                    }
                });
                let gate_up = drag_gate_paint.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, _cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        gate_up.set(None);
                    }
                });
            },
        )
        .absolute()
        .inset_0();

        div()
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .child(layout_and_gate_probe)
            .child(ungrouped_section)
            .child(favorites_section)
            .children(rendered_groups)
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_payload(
        item_id: i64,
        origin_index: usize,
        source_group_id: Option<i64>,
        is_favorite: bool,
        is_favorite_copy: bool,
    ) -> CardDragPayload {
        CardDragPayload {
            id_prefix: "host",
            item_id,
            origin_index,
            source_group_id,
            is_favorite,
            is_favorite_copy,
            card_width: 300.0,
            visual: CardDragVisual {
                title: format!("Item-{item_id}").into(),
                subtitle: None,
                mono_line: "127.0.0.1:22".into(),
                footer_line: None,
                icon: "icons/square-terminal.svg",
                accent_color: 0x3b82f6,
                status_badge: None,
            },
        }
    }

    #[core::prelude::v1::test]
    fn card_grid_metrics_caps_at_max_width_when_viewport_fits_all_cards() {
        let min_w = 240.0;
        let max_w = 360.0;
        let gap = 12.0;

        let m_492 = compute_card_grid_metrics(492.0, min_w, max_w, gap, 2);
        assert_eq!(m_492.cols, 2);
        assert!((m_492.card_width - 240.0).abs() < 1e-2);

        let m_600 = compute_card_grid_metrics(600.0, min_w, max_w, gap, 2);
        assert_eq!(m_600.cols, 2);
        assert!((m_600.card_width - 294.0).abs() < 1e-2);

        let m_732 = compute_card_grid_metrics(732.0, min_w, max_w, gap, 2);
        assert_eq!(m_732.cols, 2);
        assert!((m_732.card_width - 360.0).abs() < 1e-2);

        let m_1200 = compute_card_grid_metrics(1200.0, min_w, max_w, gap, 2);
        assert_eq!(m_1200.cols, 2);
        assert!((m_1200.card_width - 360.0).abs() < 1e-2);

        let m_2000 = compute_card_grid_metrics(2000.0, min_w, max_w, gap, 2);
        assert_eq!(m_2000.cols, 2);
        assert!((m_2000.card_width - 360.0).abs() < 1e-2);

        let m_800 = compute_card_grid_metrics(800.0, min_w, max_w, gap, 5);
        assert_eq!(m_800.cols, 3);
        assert!((m_800.card_width - (800.0 - 24.0) / 3.0).abs() < 1e-2);

        let m_1248 = compute_card_grid_metrics(1248.0, min_w, max_w, gap, 5);
        assert_eq!(m_1248.cols, 5);
        assert!((m_1248.card_width - 240.0).abs() < 1e-2);

        let m_1900 = compute_card_grid_metrics(1900.0, min_w, max_w, gap, 5);
        assert_eq!(m_1900.cols, 5);
        assert!((m_1900.card_width - 360.0).abs() < 1e-2);

        let m_one = compute_card_grid_metrics(1400.0, min_w, max_w, gap, 1);
        assert_eq!(m_one.cols, 1);
        assert!((m_one.card_width - 360.0).abs() < 1e-2);
    }

    #[core::prelude::v1::test]
    fn grid_insert_index_maps_2d_cells_without_oscillation() {
        // 3 columns, card 300x96, gap 12 -> stride_x = 312, stride_y = 108.
        // 4 other cards -> valid insert indices 0..=4 across 2 rows.
        assert_eq!(compute_grid_insert_index(10.0, 20.0, 3, 300.0, 96.0, 12.0, 4), 0);
        assert_eq!(compute_grid_insert_index(290.0, 20.0, 3, 300.0, 96.0, 12.0, 4), 0);
        assert_eq!(compute_grid_insert_index(320.0, 20.0, 3, 300.0, 96.0, 12.0, 4), 1);
        assert_eq!(compute_grid_insert_index(640.0, 20.0, 3, 300.0, 96.0, 12.0, 4), 2);
        // Row 1
        assert_eq!(compute_grid_insert_index(50.0, 120.0, 3, 300.0, 96.0, 12.0, 4), 3);
        assert_eq!(compute_grid_insert_index(350.0, 120.0, 3, 300.0, 96.0, 12.0, 4), 4);
        // Beyond last card clamps cleanly to `other_count`.
        assert_eq!(compute_grid_insert_index(700.0, 120.0, 3, 300.0, 96.0, 12.0, 4), 4);
        // Header above row 0 maps cleanly to row 0.
        assert_eq!(compute_grid_insert_index(50.0, -20.0, 3, 300.0, 96.0, 12.0, 4), 0);
    }

    #[core::prelude::v1::test]
    fn trailing_spacers_align_partial_rows_without_adding_extra_columns() {
        assert_eq!(trailing_spacer_count(0, 3), 0);
        assert_eq!(trailing_spacer_count(2, 1), 0);
        assert_eq!(trailing_spacer_count(2, 2), 0);
        assert_eq!(trailing_spacer_count(1, 3), 2);
        assert_eq!(trailing_spacer_count(3, 3), 0);
        assert_eq!(trailing_spacer_count(4, 3), 2);
        assert_eq!(trailing_spacer_count(5, 3), 1);
    }

    #[core::prelude::v1::test]
    fn drag_threshold_filters_click_jitter() {
        let origin = point(px(100.0), px(100.0));
        assert!(!exceeds_card_drag_threshold(origin, point(px(103.0), px(102.0))));
        assert!(exceeds_card_drag_threshold(origin, point(px(106.0), px(100.0))));
        assert!(exceeds_card_drag_threshold(origin, point(px(100.0), px(107.0))));
    }

    #[core::prelude::v1::test]
    fn resolve_slots_tracks_cursor_index_and_restores_origin_on_favorites_hover() {
        let group_a = [10, 20, 30, 40];
        let group_b = [50, 60];
        let fav_items = [50];
        let drag = dummy_payload(20, 1, Some(1), false, false);

        // 1. Hovering own group (Group 1) at slot 2 -> preview moves to slot 2 in place!
        let own = resolve_section_slots(
            CardDropTarget::Group(1),
            &group_a,
            Some((
                &drag,
                Some(ActiveDropHover {
                    target: CardDropTarget::Group(1),
                    insert_index: 2,
                }),
            )),
        );
        assert_eq!(
            own,
            vec![
                ResolvedSlot { item_id: 10, kind: SlotKind::Real },
                ResolvedSlot { item_id: 30, kind: SlotKind::Real },
                ResolvedSlot { item_id: 20, kind: SlotKind::DimmedOrigin },
                ResolvedSlot { item_id: 40, kind: SlotKind::Real },
            ]
        );

        // 2. Hovering Group 2 at cursor index 0 -> vacated from Group 1, inserted at 0 in Group 2!
        let hover_g2 = Some(ActiveDropHover {
            target: CardDropTarget::Group(2),
            insert_index: 0,
        });
        let src_vacated =
            resolve_section_slots(CardDropTarget::Group(1), &group_a, Some((&drag, hover_g2)));
        assert_eq!(
            src_vacated.iter().map(|s| s.item_id).collect::<Vec<_>>(),
            vec![10, 30, 40]
        );
        let dst_preview =
            resolve_section_slots(CardDropTarget::Group(2), &group_b, Some((&drag, hover_g2)));
        assert_eq!(
            dst_preview,
            vec![
                ResolvedSlot { item_id: 20, kind: SlotKind::PreviewInsert },
                ResolvedSlot { item_id: 50, kind: SlotKind::Real },
                ResolvedSlot { item_id: 60, kind: SlotKind::Real },
            ]
        );

        // 3. Hovering Favorites at cursor index 1 -> restored as Real in Group 1 AND previewed at 1 in Favorites!
        let hover_fav = Some(ActiveDropHover {
            target: CardDropTarget::Favorites,
            insert_index: 1,
        });
        let src_restored =
            resolve_section_slots(CardDropTarget::Group(1), &group_a, Some((&drag, hover_fav)));
        assert_eq!(src_restored.len(), 4);
        assert_eq!(
            src_restored[1],
            ResolvedSlot { item_id: 20, kind: SlotKind::Real }
        );

        let fav_preview =
            resolve_section_slots(CardDropTarget::Favorites, &fav_items, Some((&drag, hover_fav)));
        assert_eq!(
            fav_preview,
            vec![
                ResolvedSlot { item_id: 50, kind: SlotKind::Real },
                ResolvedSlot { item_id: 20, kind: SlotKind::PreviewInsert },
            ]
        );
    }

    #[core::prelude::v1::test]
    fn flip_2d_animates_cross_row_reflow_and_favorites_restore() {
        let mut grid = SectionGridFlipState::default();
        let t0 = Instant::now() - Duration::from_secs(2);
        let dur = Duration::from_millis(240);
        let card_w = 300.0;
        let card_h = 96.0;
        let gap = 12.0;
        let stride_x = card_w + gap; // 312.0
        let stride_y = card_h + gap; // 108.0

        let full = [1, 2, 3, 4, 5].map(|id| ResolvedSlot {
            item_id: id,
            kind: SlotKind::Real,
        });
        let (_, h_ov, anim) =
            grid.sync_and_step(&full, 3, card_w, card_h, gap, 0.0, true, true, None, t0, dur);
        assert!(!anim);
        assert!(h_ov.is_none());

        // Vacate card 1 -> card 4 wraps diagonally UP from (0,1) to (2,0)!
        let vacated = [2, 3, 4, 5].map(|id| ResolvedSlot {
            item_id: id,
            kind: SlotKind::Real,
        });
        let (slots_v, _, anim_v) =
            grid.sync_and_step(&vacated, 3, card_w, card_h, gap, 0.0, true, false, None, t0, dur);
        assert!(anim_v);
        let card4 = slots_v.iter().find(|s| s.item_id == 4).unwrap();
        let [dx4, dy4] = card4.offset.current();
        assert!((dx4 - (-2.0 * stride_x)).abs() < 1e-2);
        assert!((dy4 - stride_y).abs() < 1e-2);

        // Settle vacated state.
        let t1 = t0 + Duration::from_millis(16);
        let _ =
            grid.sync_and_step(&vacated, 3, card_w, card_h, gap, 0.0, true, false, None, t1, dur);
        let t2 = t1 + Duration::from_millis(300);
        let _ =
            grid.sync_and_step(&vacated, 3, card_w, card_h, gap, 0.0, true, false, None, t2, dur);

        // Hover Favorites -> card 1 is restored at index 0 with enter pop AND
        // card 4 glides diagonally back DOWN from (2,0) to (0,1)!
        let (slots_r, _, anim_r) =
            grid.sync_and_step(&full, 3, card_w, card_h, gap, 0.0, true, false, Some(1), t2, dur);
        assert!(anim_r);
        let card1 = slots_r.iter().find(|s| s.item_id == 1).unwrap();
        assert!(card1.enter_running, "restored card must animate back in");
        let card4_back = slots_r.iter().find(|s| s.item_id == 4).unwrap();
        let [dx4b, dy4b] = card4_back.offset.current();
        assert!((dx4b - (2.0 * stride_x)).abs() < 1e-2);
        assert!((dy4b - (-stride_y)).abs() < 1e-2);
    }

    #[core::prelude::v1::test]
    fn seamless_drop_handoff_from_preview_to_real_has_zero_reenter() {
        let mut grid = SectionGridFlipState::default();
        let t0 = Instant::now() - Duration::from_secs(2);
        let dur = Duration::from_millis(240);

        let initial = [ResolvedSlot {
            item_id: 1,
            kind: SlotKind::Real,
        }];
        let _ = grid.sync_and_step(&initial, 3, 300.0, 96.0, 12.0, 0.0, true, true, None, t0, dur);

        let with_preview = [
            ResolvedSlot {
                item_id: 1,
                kind: SlotKind::Real,
            },
            ResolvedSlot {
                item_id: 2,
                kind: SlotKind::PreviewInsert,
            },
        ];
        let _ = grid.sync_and_step(
            &with_preview,
            3,
            300.0,
            96.0,
            12.0,
            0.0,
            true,
            false,
            None,
            t0,
            dur,
        );
        let t1 = t0 + Duration::from_secs(1);
        let _ = grid.sync_and_step(
            &with_preview,
            3,
            300.0,
            96.0,
            12.0,
            0.0,
            true,
            false,
            None,
            t1,
            dur,
        );

        let committed = [
            ResolvedSlot {
                item_id: 1,
                kind: SlotKind::Real,
            },
            ResolvedSlot {
                item_id: 2,
                kind: SlotKind::Real,
            },
        ];
        let (slots_after, _, anim_after) =
            grid.sync_and_step(&committed, 3, 300.0, 96.0, 12.0, 0.0, true, false, None, t1, dur);
        assert!(!anim_after, "drop handoff should not replay enter or FLIP");
        let card2 = slots_after.iter().find(|s| s.item_id == 2).unwrap();
        assert!((card2.enter_cur - 1.0).abs() < 1e-4);
        assert_eq!(card2.offset.current(), [0.0, 0.0]);
    }
}
