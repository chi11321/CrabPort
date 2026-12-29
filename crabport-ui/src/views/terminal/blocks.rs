//! GPUI presentation layer for Blocks-style command-block mode.
//!
//! All headless state, prompt/CWD parsing, command completion, and AI bridge
//! logic live in the standalone [`crabport_blocks`] crate; this module wraps
//! [`BlockEngine`] + [`CompletionEngine`] with GPUI input, scroll, selectable
//! ANSI output, tooltips, and declarative animations.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use crabport_terminal::terminal::TerminalSession;
pub use crabport_blocks::{
    AvailableCommands, CompletionContext, CompletionEngine, CompletionItem, CompletionKind,
    PendingExternalBlock, RemoteEntryHint, BlockAiBridge, CommandBlock, BlockAiSummary,
    BlockStatus, BlockEngine, BlockEnginePrefs, BlockLine, BlockSpan, BlockSyncMsg,
    build_remote_commands_probe, build_remote_ls_command, local_available_commands,
    parse_ls_1ap_output, parse_remote_commands_output, preserve_indent_spaces,
};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::preset::reveal::Reveal;
use gpui_animation::track::{MotionScalar, lerp_hsla};
use gpui_component::input::{
    Enter, Escape, IndentInline, InputEvent, MoveDown, MoveUp, Textarea, TextareaState,
};
use gpui_component::{Sizable, Size};
use rust_i18n::t;

use crate::color::*;
use crate::components::scroll::ScrollView;
use crate::components::tooltip::TooltipController;
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, SPRING_POPOVER, duration_base,
    duration_fast, duration_moderate, duration_popover, duration_slower,
};
use crate::views::terminal::color::ansi_color_to_rgb;
use crate::views::terminal::fonts::{font_family, palette};

/// Maximum lines rendered inside one expanded block card in the UI.
const MAX_RENDERED_LINES_PER_BLOCK: usize = 300;
const BLOCKS_TOP_PAD_SINGLE: f32 = 12.0;
const BLOCKS_TOP_PAD_MULTI: f32 = 34.0;

/// Active mouse text selection inside a single Blocks command block's output.
#[derive(Clone, Debug)]
pub struct BlockOutputSelection {
    pub block_id: u64,
    pub anchor: usize,
    pub head: usize,
    pub dragging: bool,
    pub text: SharedString,
}

impl BlockOutputSelection {
    pub fn range(&self) -> Range<usize> {
        let len = self.text.len();
        let a = self.anchor.min(len);
        let b = self.head.min(len);
        if a <= b { a..b } else { b..a }
    }

    pub fn is_empty(&self) -> bool {
        let r = self.range();
        r.start >= r.end
    }

    pub fn selected_text(&self) -> Option<String> {
        let r = self.range();
        if r.start >= r.end {
            return None;
        }
        let s = self.text.as_ref().get(r)?;
        // Normalize non-breaking indentation spaces back to plain ASCII spaces
        // so copied output pastes cleanly into editors or shells.
        Some(s.replace('\u{00A0}', " "))
    }
}

/// Mouse selection lifecycle event emitted by [`BlockSelectableOutput`].
#[derive(Clone, Debug)]
pub enum BlockOutputSelEvent {
    Begin {
        block_id: u64,
        anchor: usize,
        head: usize,
        dragging: bool,
        text: SharedString,
    },
    Drag {
        block_id: u64,
        head: usize,
    },
    End {
        block_id: u64,
    },
}

/// Per-pane Blocks Mode controller state stored inside [`super::TerminalView`].
pub struct BlocksState {
    pub engine: BlockEngine,
    pub completion: CompletionEngine,
    pub input_state: Option<Entity<TextareaState>>,
    pub scroll_handle: ScrollHandle,
    /// Active mouse text selection within a single Blocks block's output area.
    pub output_selection: Option<BlockOutputSelection>,
    /// When set, the very next `InputEvent::Change` refreshes inline ghost text
    /// without re-opening the completion popup (used right after accepting a
    /// completed command or restoring a history entry).
    pub suppress_auto_open_once: bool,
    /// Installed commands discovered on a remote SSH host's `$PATH`.
    pub remote_available_commands: Option<Arc<AvailableCommands>>,
    /// Prevents launching duplicate remote `$PATH` probes for the same session.
    pub remote_commands_probe_started: bool,
    /// Smoothly animated top clearance (px) above the block list (`12px` in
    /// single-tab mode, `38px` in multi-pane mode). Stored on the persistent
    /// `Entity<TerminalView>` so reparenting into a split group keeps the
    /// glide intact and automatically follows `gpui_animation::set_time_scale`.
    top_pad: MotionScalar,
    /// Settled-on-init focus progress (`0.0` rest → `1.0` focused) for the
    /// composer border so entering/exiting Blocks Mode never replays a spurious
    /// border fade-in.
    composer_focus_anim: Option<MotionScalar>,
    /// Per-block settled-on-init selection progress (`0.0` rest → `1.0`
    /// selected) so block card borders ease only when selection actually
    /// changes, never flickering during Blocks Mode transitions.
    block_select_anims: HashMap<u64, MotionScalar>,
    /// Cached snapshot of the most recent non-empty completion list so the
    /// popup keeps its rows intact while smoothly collapsing out on close.
    last_popup_items: Vec<CompletionItem>,
    last_popup_selected: usize,
    /// Spring-eased height (px) for item-count changes while the completion
    /// menu is open (matching `Dropdown`); snapped on open and held on close so
    /// open/close uses pure non-scaling `Popover` slide + fade.
    comp_menu_height: MotionScalar,
    comp_menu_was_open: bool,
}

impl Default for BlocksState {
    fn default() -> Self {
        Self::new()
    }
}

impl BlocksState {
    pub fn new() -> Self {
        Self {
            engine: BlockEngine::new(),
            completion: CompletionEngine::new(),
            input_state: None,
            scroll_handle: ScrollHandle::new(),
            output_selection: None,
            suppress_auto_open_once: false,
            remote_available_commands: None,
            remote_commands_probe_started: false,
            top_pad: MotionScalar::new([BLOCKS_TOP_PAD_SINGLE]),
            composer_focus_anim: None,
            block_select_anims: HashMap::new(),
            last_popup_items: Vec::new(),
            last_popup_selected: 0,
            comp_menu_height: MotionScalar::new([0.0]),
            comp_menu_was_open: false,
        }
    }

    pub fn blocks(&self) -> &[CommandBlock] {
        &self.engine.blocks
    }

    pub fn selected_block(&self) -> Option<u64> {
        self.engine.selected_block
    }

    pub fn set_selected_block(&mut self, block_id: Option<u64>) {
        self.engine.selected_block = block_id;
    }

    pub fn detected_cwd(&self) -> Option<&str> {
        self.engine.detected_cwd.as_deref()
    }

    pub fn has_running_block(&self) -> bool {
        self.engine.has_running_block()
    }

    pub fn has_output_selection(&self) -> bool {
        self.output_selection
            .as_ref()
            .is_some_and(|s| !s.is_empty())
    }

    pub fn selected_output_text(&self) -> Option<String> {
        self.output_selection
            .as_ref()
            .and_then(BlockOutputSelection::selected_text)
    }

    pub fn clear_output_selection(&mut self) {
        self.output_selection = None;
    }

    /// Apply a mouse selection update from [`BlockSelectableOutput`].
    /// Returns `true` if a plain click ended with an empty selection (so the
    /// caller can return keyboard focus to the composer input).
    pub fn apply_output_selection(&mut self, ev: BlockOutputSelEvent) -> bool {
        match ev {
            BlockOutputSelEvent::Begin {
                block_id,
                anchor,
                head,
                dragging,
                text,
            } => {
                self.engine.selected_block = Some(block_id);
                self.output_selection = Some(BlockOutputSelection {
                    block_id,
                    anchor,
                    head,
                    dragging,
                    text,
                });
                false
            }
            BlockOutputSelEvent::Drag { block_id, head } => {
                if let Some(sel) = &mut self.output_selection
                    && sel.block_id == block_id
                    && sel.dragging
                {
                    sel.head = head;
                }
                false
            }
            BlockOutputSelEvent::End { block_id } => {
                if let Some(sel) = &mut self.output_selection
                    && sel.block_id == block_id
                {
                    sel.dragging = false;
                    if sel.is_empty() {
                        self.output_selection = None;
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Update the target top clearance when switching between single-tab and
    /// multi-pane split layouts.
    pub fn set_multi_pane_clearance(&mut self, multi_pane: bool, animate: bool) {
        let target = if multi_pane {
            BLOCKS_TOP_PAD_MULTI
        } else {
            BLOCKS_TOP_PAD_SINGLE
        };
        if (self.top_pad.target()[0] - target).abs() < 0.01 {
            return;
        }
        let dur = duration_moderate();
        if !animate || self.engine.blocks.is_empty() || dur.is_zero() {
            self.top_pad.snap([target]);
        } else {
            self.top_pad
                .retarget([target], dur, EASE_FLUID, Instant::now(), true);
        }
    }

    /// Sample the current animated top padding (in px) and request another
    /// animation frame while moving.
    pub fn sample_top_pad(&mut self, window: &mut Window) -> f32 {
        let moving = self.top_pad.advance(Instant::now());
        if moving {
            window.request_animation_frame();
        }
        self.top_pad.current()[0]
    }

    /// Sample smoothly eased composer focus progress (`0.0..=1.0`). Initializes
    /// already settled at `focused` on first render (and snaps while the Blocks
    /// enter/exit transition is in flight) so border colors never flicker or
    /// replay when toggling Blocks Mode.
    pub fn sample_composer_focus(
        &mut self,
        focused: bool,
        animate: bool,
        window: &mut Window,
    ) -> f32 {
        let target = if focused { 1.0 } else { 0.0 };
        let track = self
            .composer_focus_anim
            .get_or_insert_with(|| MotionScalar::new([target]));
        if (track.target()[0] - target).abs() > 0.001 {
            let dur = duration_base();
            if !animate || dur.is_zero() {
                track.snap([target]);
            } else {
                track.retarget([target], dur, EASE_FLUID, Instant::now(), false);
            }
        }
        if track.advance(Instant::now()) {
            window.request_animation_frame();
        }
        track.current()[0]
    }

    /// Sample smoothly eased block selection progress (`0.0..=1.0`) for
    /// `block_id`, initialized already settled so newly mounted blocks never
    /// flash their border on Blocks Mode enter.
    pub fn sample_block_select(
        &mut self,
        block_id: u64,
        selected: bool,
        animate: bool,
        window: &mut Window,
    ) -> f32 {
        let target = if selected { 1.0 } else { 0.0 };
        let track = self
            .block_select_anims
            .entry(block_id)
            .or_insert_with(|| MotionScalar::new([target]));
        if (track.target()[0] - target).abs() > 0.001 {
            let dur = duration_moderate();
            if !animate || dur.is_zero() {
                track.snap([target]);
            } else {
                track.retarget([target], dur, EASE_FLUID, Instant::now(), false);
            }
        }
        if track.advance(Instant::now()) {
            window.request_animation_frame();
        }
        track.current()[0]
    }

    /// Sample completion menu height (px):
    /// - When opening from closed, snaps immediately to `target_h` so open uses
    ///   a pure non-scaling `Popover` slide + fade.
    /// - While already open and candidates are added/removed, smoothly eases
    ///   height with `Dropdown`'s `duration_slower()` + `SPRING_POPOVER`.
    /// - While closing, holds the last open height so `Popover` exit slides &
    ///   fades out without collapsing height.
    pub fn sample_comp_menu_height(
        &mut self,
        open: bool,
        target_h: f32,
        window: &mut Window,
    ) -> f32 {
        if open {
            if !self.comp_menu_was_open {
                self.comp_menu_height.snap([target_h]);
            } else if (self.comp_menu_height.target()[0] - target_h).abs() > 0.25 {
                let dur = duration_slower();
                if dur.is_zero() {
                    self.comp_menu_height.snap([target_h]);
                } else {
                    self.comp_menu_height.retarget(
                        [target_h],
                        dur,
                        SPRING_POPOVER,
                        Instant::now(),
                        false,
                    );
                }
            }
        }
        self.comp_menu_was_open = open;
        if self.comp_menu_height.advance(Instant::now()) {
            window.request_animation_frame();
        }
        self.comp_menu_height.current()[0].max(0.0)
    }

    pub fn submit_command(
        &mut self,
        raw_cmd: &str,
        cwd_hint: Option<&str>,
        session: &Arc<TerminalSession>,
        prefs: BlockEnginePrefs,
    ) -> Option<Vec<u8>> {
        self.completion.reset();
        self.output_selection = None;
        let out = self
            .engine
            .submit_command_with_prefs(raw_cmd, cwd_hint, session, prefs);
        if self.block_select_anims.len() > self.engine.blocks.len() + 16 {
            let live_ids: std::collections::HashSet<u64> =
                self.engine.blocks.iter().map(|b| b.id).collect();
            self.block_select_anims.retain(|id, _| live_ids.contains(id));
        }
        out
    }

    pub fn clear_blocks(&mut self) {
        self.output_selection = None;
        self.block_select_anims.clear();
        self.engine.clear_blocks();
    }

    pub fn adopt_external_blocks(&mut self, pending: Vec<PendingExternalBlock>) -> bool {
        self.engine.adopt_external_blocks(pending)
    }

    pub fn toggle_collapse(&mut self, block_id: u64) {
        if self
            .output_selection
            .as_ref()
            .is_some_and(|s| s.block_id == block_id)
        {
            self.output_selection = None;
        }
        self.engine.toggle_collapse(block_id);
    }

    /// Move block selection up (`delta = -1`) or down (`delta = +1`).
    pub fn select_adjacent_block(&mut self, delta: isize) -> bool {
        let len = self.engine.blocks.len();
        if len == 0 {
            return false;
        }
        let cur_idx = self
            .engine
            .selected_block
            .and_then(|id| self.engine.blocks.iter().position(|b| b.id == id));
        let next_idx = match cur_idx {
            Some(i) => (i as isize + delta).clamp(0, len as isize - 1) as usize,
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        let next_id = self.engine.blocks[next_idx].id;
        if self.engine.selected_block != Some(next_id) {
            self.engine.selected_block = Some(next_id);
            true
        } else {
            false
        }
    }

    pub fn navigate_history(
        &mut self,
        older: bool,
        current_input: &str,
        history: &[String],
    ) -> Option<String> {
        self.engine.navigate_history(older, current_input, history)
    }

    /// Sync the currently running block (and fallback prompt CWD) from the
    /// live `alacritty_terminal` grid using CrabPort's active theme palette.
    pub fn sync_from_session(
        &mut self,
        session: &Arc<TerminalSession>,
        prefs: BlockEnginePrefs,
    ) -> bool {
        let pal = palette();
        let default_bg = term_bg();
        self.engine
            .sync_from_session(session, default_bg, prefs, |c| ansi_color_to_rgb(c, pal))
    }

    /// Consume and execute any pending auto-scroll-to-bottom after rendering.
    pub fn flush_scroll_bottom(&mut self) {
        if self.engine.pending_scroll_bottom {
            self.engine.pending_scroll_bottom = false;
            self.scroll_handle.scroll_to_bottom();
        }
    }
}

// ---------------------------------------------------------------------------
// Blocks Mode UI rendering
// ---------------------------------------------------------------------------

pub struct BlocksRenderCallbacks {
    pub on_copy_command: Rc<dyn Fn(String, &mut App)>,
    pub on_copy_output: Rc<dyn Fn(String, &mut App)>,
    pub on_rerun: Rc<dyn Fn(String, &mut App)>,
    pub on_toggle_collapse: Rc<dyn Fn(u64, &mut App)>,
    pub on_select_block: Rc<dyn Fn(u64, &mut App)>,
    pub on_output_selection: Rc<dyn Fn(BlockOutputSelEvent, &mut Window, &mut App)>,
    pub on_copy_selection: Rc<dyn Fn(&mut App) -> bool>,
    pub on_interrupt: Rc<dyn Fn(&mut App)>,
    pub on_clear: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_submit: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_history_nav: Rc<dyn Fn(bool, &mut Window, &mut App)>,
    pub on_accept_completion: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_confirm_and_run_completion: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_pick_completion: Rc<dyn Fn(usize, &mut Window, &mut App)>,
    pub on_move_completion: Rc<dyn Fn(isize, &mut App)>,
    pub on_dismiss_completion: Rc<dyn Fn(&mut App)>,
    pub on_select_adjacent_block: Rc<dyn Fn(isize, &mut App)>,
    pub on_toggle_selected_block: Rc<dyn Fn(&mut App)>,
    pub on_rerun_selected_block: Rc<dyn Fn(&mut App)>,
    pub on_copy_selected_block: Rc<dyn Fn(&mut App)>,
}

/// Focus the Blocks composer's `InputState` via its own `.focus(window, cx)`
/// method so `gpui-component` immediately starts its cursor blink timer (and
/// defers a follow-up focus pass on first creation so newly opened tabs still
/// blink once mounted).
pub fn focus_blocks_input(
    blocks: &mut BlocksState,
    window: &mut Window,
    cx: &mut Context<super::TerminalView>,
) -> FocusHandle {
    let was_new = blocks.input_state.is_none();
    let input_state = ensure_blocks_input_state(blocks, window, cx);
    input_state.update(cx, |s, cx| {
        s.focus(window, cx);
    });
    let fh = input_state.read(cx).focus_handle(cx);
    if was_new {
        let input_for_defer = input_state.clone();
        window.defer(cx, move |window, cx| {
            input_for_defer.update(cx, |s, cx| {
                s.focus(window, cx);
            });
        });
    }
    fh
}

/// Ensure the Blocks composer's `TextareaState` is initialized and subscribed.
pub fn ensure_blocks_input_state(
    blocks: &mut BlocksState,
    window: &mut Window,
    cx: &mut Context<super::TerminalView>,
) -> Entity<TextareaState> {
    if let Some(existing) = &blocks.input_state {
        return existing.clone();
    }
    let state = cx.new(|cx| {
        TextareaState::new(window, cx)
            .auto_grow(1, 6)
            .submit_on_enter(true)
            .placeholder(t!("terminal.blocks_placeholder").to_string())
    });
    cx.subscribe_in(&state, window, |this, _state, event, window, cx| match event {
        // Plain Enter submits the command; Shift+Enter inserts a newline.
        InputEvent::PressEnter { shift, .. } => {
            if !*shift {
                this.submit_blocks_input(window, cx);
            }
        }
        InputEvent::Change => {
            this.on_blocks_draft_changed(window, cx);
        }
        InputEvent::Focus | InputEvent::Blur => {
            if matches!(event, InputEvent::Blur) {
                this.blocks.completion.dismiss();
            }
            cx.notify();
        }
    })
    .detach();
    blocks.input_state = Some(state.clone());
    state
}

/// Render the full Blocks-style block feed + pinned bottom composer bar +
/// floating command-completion menu.
#[allow(clippy::too_many_arguments)]
pub fn render_blocks_view(
    pane_id: u64,
    blocks: &mut BlocksState,
    input_state: &Entity<TextareaState>,
    input_focused: bool,
    multi_pane: bool,
    pane_active: bool,
    sync_input: bool,
    completion_enabled: bool,
    transition_p: f32,
    top_pad: Pixels,
    cwd_label: &str,
    host_label: &str,
    font_size: Pixels,
    tooltip: Option<Entity<TooltipController>>,
    callbacks: BlocksRenderCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mono_family = font_family();
    let has_running = blocks.has_running_block();
    let block_count = blocks.engine.blocks.len();
    // Inactive split panes now receive a clean translucent dimming veil from
    // `PaneFocusGlow`, so every Blocks pane uses the unified `term_bg()` canvas.
    let canvas_bg = rgb(term_bg());
    let list_px = if multi_pane { px(8.0) } else { px(12.0) };
    let list_gap = if multi_pane { px(8.0) } else { px(10.0) };

    let animate_borders = transition_p >= 0.999;

    let blocks_body: AnyElement = if blocks.engine.blocks.is_empty() {
        div()
            .flex_1()
            .min_w_0()
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .px(list_px)
            .pb_2()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .font_family(mono_family.clone())
                    .text_size(px(11.0))
                    .text_color(rgba((text_muted() << 8) | if pane_active { 0x80 } else { 0x4C }))
                    .truncate()
                    .child(t!("terminal.blocks_empty_hint").to_string()),
            )
            .into_any_element()
    } else {
        // Reserve top clearance (12px single-tab ↔ 34px multi-pane, smoothly
        // eased) so the first Blocks block's action bar never sits underneath
        // `PaneFloatingPill` (`top: 8px, height: 26px`).
        let mut list = div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(list_gap)
            .px(list_px)
            .pb_2p5()
            .pt(top_pad);

        let selected_id = blocks.engine.selected_block;
        let block_select_ps: Vec<f32> = blocks
            .engine
            .blocks
            .iter()
            .map(|b| (b.id, pane_active && selected_id == Some(b.id)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(id, sel)| blocks.sample_block_select(id, sel, animate_borders, window))
            .collect();

        for (block, select_p) in blocks.engine.blocks.iter().zip(block_select_ps) {
            let block_sel = blocks
                .output_selection
                .as_ref()
                .filter(|s| s.block_id == block.id);
            list = list.child(render_command_block(
                pane_id,
                block,
                select_p,
                multi_pane,
                pane_active,
                block_sel,
                &mono_family,
                font_size,
                tooltip.clone(),
                &callbacks,
                window,
                cx,
            ));
        }

        ScrollView::new(ElementId::Name(format!("blocks-scroll-{pane_id}").into()))
            .handle(blocks.scroll_handle.clone())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .size_full()
            .child(list)
            .into_any_element()
    };

    // Completion popup:
    // - Open / close uses non-scaling directional `Popover` motion (bottom-to-top
    //   12px slide + opacity fade over `duration_popover()` / `EASE_FLUID`).
    // - Candidate count changes while open smoothly ease height using
    //   `Dropdown`'s `duration_slower()` + `SPRING_POPOVER`.
    let comp_visible = completion_enabled
        && input_focused
        && blocks.completion.open
        && !blocks.completion.items.is_empty();
    if comp_visible {
        blocks.last_popup_items = blocks.completion.items.clone();
        blocks.last_popup_selected = blocks.completion.selected;
    }
    let comp_presence = Presence::new(
        ElementId::Name(format!("blocks-comp-presence-{pane_id}").into()),
        comp_visible,
        duration_popover(),
        EASE_FLUID,
    )
    .sample(window, cx);

    const COMP_ROW_H: f32 = 26.0;
    let display_count = if comp_visible {
        blocks.completion.items.len()
    } else {
        blocks.last_popup_items.len()
    };
    let natural_menu_h = if display_count > 0 {
        let n = display_count as f32;
        (n * COMP_ROW_H + (n - 1.0).max(0.0) * 2.0 + 10.0).min(240.0)
    } else {
        0.0
    };
    let cur_menu_h = blocks.sample_comp_menu_height(comp_visible, natural_menu_h, window);
    let show_comp_popup = comp_presence.is_mounted() && display_count > 0;
    if !show_comp_popup && !comp_visible && !blocks.last_popup_items.is_empty() {
        blocks.last_popup_items.clear();
    }
    let display_items = if comp_visible {
        &blocks.completion.items
    } else {
        &blocks.last_popup_items
    };

    let comp_popup: Option<AnyElement> = if show_comp_popup {
        let opacity = comp_presence.progress.clamp(0.0, 1.0);
        let mut popup_rows = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_1();

        let raw_sel = if comp_visible {
            blocks.completion.selected
        } else {
            blocks.last_popup_selected
        };
        let selected_idx = raw_sel.min(display_items.len().saturating_sub(1));
        for (idx, item) in display_items.iter().enumerate() {
            let is_sel = idx == selected_idx;
            let on_pick = callbacks.on_pick_completion.clone();
            let (badge_text, badge_color) = match item.kind {
                CompletionKind::History => {
                    (t!("terminal.blocks_comp_history").to_string(), term_yellow())
                }
                CompletionKind::Command => {
                    (t!("terminal.blocks_comp_cmd").to_string(), input_border_focused())
                }
                CompletionKind::Subcommand => {
                    (t!("terminal.blocks_comp_sub").to_string(), term_cyan())
                }
                CompletionKind::Directory => {
                    (t!("terminal.blocks_comp_dir").to_string(), term_green())
                }
                CompletionKind::File => {
                    (t!("terminal.blocks_comp_file").to_string(), text_muted())
                }
            };
            let row_bg = if is_sel {
                rgba((surface_hover() << 8) | 0xE8)
            } else {
                rgba((surface_hover() << 8) | 0x00)
            };
            let row_hover_bg = rgba((surface_hover() << 8) | 0xB8);

            popup_rows = popup_rows.child(
                div()
                    .id(ElementId::Name(format!("blocks-comp-row-{pane_id}-{idx}").into()))
                    .w_full()
                    .min_w_0()
                    .h(px(COMP_ROW_H))
                    .px_2()
                    .rounded(RADIUS_SM)
                    .bg(row_bg)
                    .hover(move |s| {
                        if is_sel {
                            s.bg(row_bg)
                        } else {
                            s.bg(row_hover_bg)
                        }
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .when(comp_visible, |el| {
                        el.on_mouse_down(MouseButton::Left, move |_e, window, cx| {
                            cx.stop_propagation();
                            on_pick(idx, window, cx);
                        })
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .px_1()
                                    .py_0p5()
                                    .rounded(RADIUS_SM)
                                    .bg(rgba((badge_color << 8) | 0x22))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(badge_color))
                                    .flex_shrink_0()
                                    .child(badge_text),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .font_family(mono_family.clone())
                                    .text_size(px(12.0))
                                    .text_color(rgb(if is_sel {
                                        text_primary()
                                    } else {
                                        term_fg()
                                    }))
                                    .truncate()
                                    .child(item.label.clone()),
                            ),
                    )
                    .when_some(item.description.clone(), |el, desc| {
                        el.child(
                            div()
                                .max_w(px(180.0))
                                .min_w_0()
                                .text_size(px(10.5))
                                .text_color(rgb(text_muted()))
                                .truncate()
                                .child(desc),
                        )
                    }),
            );
        }

        let popup_pad_x = if multi_pane { px(8.0) } else { px(12.0) };
        // Popover-style directional slide (12px bottom-to-top on open,
        // top-to-bottom on close) resting 4px above the composer.
        let slide_mb = px(4.0 - (1.0 - opacity) * 12.0);
        Some(
            div()
                .absolute()
                .left(popup_pad_x)
                .right(popup_pad_x)
                .bottom_full()
                .mb(slide_mb)
                .h(px(cur_menu_h))
                .opacity(opacity)
                .rounded(RADIUS_LG)
                .bg(rgba((command_bg() << 8) | 0xFA))
                .border_1()
                .border_color(rgba((command_border() << 8) | 0xCC))
                .overflow_hidden()
                .when(comp_visible, |el| el.occlude())
                .on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                    cx.stop_propagation();
                })
                .child(popup_rows)
                .into_any_element(),
        )
    } else {
        None
    };

    // Pinned bottom Blocks-style composer panel
    let on_interrupt = callbacks.on_interrupt.clone();
    let on_clear = callbacks.on_clear.clone();
    let on_submit = callbacks.on_submit.clone();
    let on_history_nav = callbacks.on_history_nav.clone();
    let on_history_nav_down = callbacks.on_history_nav.clone();
    let on_accept_completion = callbacks.on_accept_completion.clone();
    let on_accept_completion_key = callbacks.on_accept_completion.clone();
    let on_confirm_and_run = callbacks.on_confirm_and_run_completion.clone();
    let on_move_completion_up = callbacks.on_move_completion.clone();
    let on_move_completion_down = callbacks.on_move_completion.clone();
    let on_dismiss_completion = callbacks.on_dismiss_completion.clone();
    let on_select_adj_block = callbacks.on_select_adjacent_block.clone();
    let on_toggle_sel_block = callbacks.on_toggle_selected_block.clone();
    let on_rerun_sel_block = callbacks.on_rerun_selected_block.clone();
    let on_copy_sel_block = callbacks.on_copy_selected_block.clone();
    let on_copy_selection_key = callbacks.on_copy_selection.clone();
    let on_interrupt_key = callbacks.on_interrupt.clone();
    let on_clear_key = callbacks.on_clear.clone();
    let input_for_keys = input_state.clone();
    let comp_open_for_keys =
        completion_enabled && blocks.completion.open && !blocks.completion.items.is_empty();
    let comp_user_navigated = comp_open_for_keys && blocks.completion.user_navigated;
    let has_comp_candidates = completion_enabled && !blocks.completion.items.is_empty();
    let has_output_sel = blocks.has_output_selection();
    let is_multiline_draft = input_state.read(cx).value().contains('\n');

    let focus_accent = if sync_input {
        term_yellow()
    } else {
        input_border_focused()
    };
    let composer_rest_border: Hsla = if pane_active {
        rgba((border() << 8) | 0xB8).into()
    } else {
        rgba((border() << 8) | 0x66).into()
    };
    let composer_focus_border: Hsla = rgba((focus_accent << 8) | 0xD8).into();
    let composer_box_bg = if pane_active {
        rgba((input_bg() << 8) | 0xF5)
    } else {
        rgba((input_bg() << 8) | 0xC8)
    };
    let composer_id = ElementId::Name(format!("blocks-composer-box-{pane_id}").into());
    let composer_pad_x = if multi_pane { px(8.0) } else { px(12.0) };
    let composer_pad_b = if multi_pane { px(8.0) } else { px(10.0) };
    let composer_inner_px = if multi_pane { px(10.0) } else { px(12.0) };
    let composer_focused_visual = pane_active && input_focused;
    let composer_focus_p =
        blocks.sample_composer_focus(composer_focused_visual, animate_borders, window);
    let composer_border_color =
        lerp_hsla(composer_rest_border, composer_focus_border, composer_focus_p);

    let stop_rest_bg = rgba((term_red() << 8) | 0x24);
    let stop_hover_bg = rgba((term_red() << 8) | 0x3D);
    let stop_id = ElementId::Name(format!("blocks-stop-btn-{pane_id}").into());
    let stop_tooltip = tooltip.clone();
    let stop_tooltip_click = tooltip.clone();
    let stop_label = t!("terminal.blocks_stop").to_string();
    let stop_label_hover = stop_label.clone();

    let run_rest_bg = rgba((input_border_focused() << 8) | 0x24);
    let run_hover_bg = rgba((input_border_focused() << 8) | 0x44);
    let run_id = ElementId::Name(format!("blocks-run-btn-{pane_id}").into());
    let run_tooltip = tooltip.clone();
    let run_tooltip_click = tooltip.clone();
    let run_label = t!("terminal.blocks_run").to_string();

    let composer = div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px(composer_pad_x)
        .pb(composer_pad_b)
        .pt_1()
        .bg(canvas_bg)
        // Stop left mouse-down bubbling to `SplitPaneFrame` (Bubble phase runs
        // AFTER the inner `Input` has already focused itself & placed the caret).
        .on_mouse_down(MouseButton::Left, |_e, _w, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id(composer_id)
                .w_full()
                .min_w_0()
                .rounded(RADIUS_LG)
                .bg(composer_box_bg)
                .border_1()
                .border_color(composer_border_color)
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(!pane_active, |el| el.opacity(0.76))
                // Context header strip (host + cwd + controls)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(composer_inner_px)
                        .py_1()
                        .border_b_1()
                        .border_color(rgba((border() << 8) | 0x4D))
                        .bg(rgba((command_bg() << 8) | 0x80))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .max_w(px(140.0))
                                        .min_w_0()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(RADIUS_SM)
                                        .bg(rgba((surface_hover() << 8) | 0x99))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .overflow_hidden()
                                        .child(
                                            svg()
                                                .path("icons/square-terminal.svg")
                                                .size(px(11.0))
                                                .flex_shrink_0()
                                                .text_color(rgb(text_muted())),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(text_primary()))
                                                .truncate()
                                                .child(host_label.to_string()),
                                        ),
                                )
                                .when(!cwd_label.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .min_w_0()
                                            .flex_1()
                                            .overflow_hidden()
                                            .child(
                                                svg()
                                                    .path("icons/folder.svg")
                                                    .size(px(11.5))
                                                    .flex_shrink_0()
                                                    .text_color(rgb(text_muted())),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(text_muted()))
                                                    .truncate()
                                                    .child(cwd_label.to_string()),
                                            ),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(
                                    Reveal::new(
                                        ElementId::Name(
                                            format!("blocks-stop-reveal-{pane_id}").into(),
                                        ),
                                        has_running,
                                    )
                                    .collapse_inline()
                                    .slide_x(px(6.0))
                                    .enter(duration_fast(), EASE_FLUID)
                                    .exit(duration_fast(), EASE_STANDARD)
                                    .child(
                                        div()
                                            .id(stop_id.clone())
                                            .px_2()
                                            .h(px(20.0))
                                            .rounded(RADIUS_SM)
                                            .bg(stop_rest_bg)
                                            .border_1()
                                            .border_color(rgba((term_red() << 8) | 0x88))
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .cursor_pointer()
                                            .with_transition(stop_id)
                                            .on_hover(move |hovered, w, cx| {
                                                if let Some(t) = &stop_tooltip {
                                                    if *hovered {
                                                        t.update(cx, |ctrl, cx| {
                                                            ctrl.show(
                                                                stop_label_hover.clone(),
                                                                w.mouse_position(),
                                                                cx,
                                                            );
                                                        });
                                                    } else {
                                                        t.update(cx, |ctrl, cx| ctrl.hide(cx));
                                                    }
                                                }
                                            })
                                            .on_click(move |_e, _w, cx| {
                                                if let Some(t) = &stop_tooltip_click {
                                                    t.update(cx, |ctrl, cx| ctrl.dismiss(cx));
                                                }
                                                cx.stop_propagation();
                                                on_interrupt(cx);
                                            })
                                            .transition_on_hover(
                                                duration_fast(),
                                                EASE_STANDARD,
                                                move |hovered, el| {
                                                    if *hovered {
                                                        el.bg(stop_hover_bg)
                                                    } else {
                                                        el.bg(stop_rest_bg)
                                                    }
                                                },
                                            )
                                            .child(
                                                svg()
                                                    .path("icons/square.svg")
                                                    .size(px(9.5))
                                                    .text_color(rgb(term_red())),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(term_red()))
                                                    .child(stop_label),
                                            ),
                                    ),
                                )
                                .child(
                                    Reveal::new(
                                        ElementId::Name(
                                            format!("blocks-clear-reveal-{pane_id}").into(),
                                        ),
                                        block_count > 0,
                                    )
                                    .collapse_inline()
                                    .slide_x(px(6.0))
                                    .enter(duration_fast(), EASE_FLUID)
                                    .exit(duration_fast(), EASE_STANDARD)
                                    .child(block_action_icon(
                                        ElementId::Name(
                                            format!("blocks-clear-btn-{pane_id}").into(),
                                        ),
                                        "icons/trash.svg",
                                        term_red(),
                                        t!("terminal.blocks_clear").to_string(),
                                        tooltip.clone(),
                                        move |w, cx| on_clear(w, cx),
                                    )),
                                ),
                        ),
                )
                // Main command input row
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(composer_inner_px)
                        .py(if multi_pane { px(5.0) } else { px(6.0) })
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap_2()
                        // Action-level capture intercepts `gpui-component`
                        // `Textarea` keybindings BEFORE it dispatches them:
                        // - `IndentInline` ("tab"): accepts/opens completion
                        //   and never lets Tab move focus or insert tabs.
                        // - `MoveUp` / `MoveDown`: navigates completion menu
                        //   when open, or cycles command history on single-line
                        //   drafts (passes through for cursor navigation inside
                        //   Shift+Enter multi-line commands).
                        // - `Enter` (without Shift): if user navigated
                        //   completions with ↑/↓, completes & executes.
                        // - `Escape`: dismisses the completion popup.
                        .capture_action(move |_: &IndentInline, window, cx| {
                            if completion_enabled {
                                on_accept_completion(window, cx);
                            }
                            cx.stop_propagation();
                        })
                        .capture_action(move |_: &MoveUp, window, cx| {
                            if comp_open_for_keys {
                                on_move_completion_up(-1, cx);
                                cx.stop_propagation();
                            } else if !is_multiline_draft {
                                on_history_nav(true, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |_: &MoveDown, window, cx| {
                            if comp_open_for_keys {
                                on_move_completion_down(1, cx);
                                cx.stop_propagation();
                            } else if !is_multiline_draft {
                                on_history_nav_down(false, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |_: &Escape, _window, cx| {
                            if comp_open_for_keys {
                                on_dismiss_completion(cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |action: &Enter, window, cx| {
                            if comp_user_navigated && !action.shift {
                                on_confirm_and_run(window, cx);
                                cx.stop_propagation();
                            }
                        })
                        // Key-down fallback for Tab (when unbound), Ctrl+C /
                        // Ctrl+L, and Blocks block shortcuts (Alt+↑/↓/Enter/R/C).
                        .capture_key_down(move |event: &KeyDownEvent, window, cx| {
                            let m = &event.keystroke.modifiers;
                            if !m.control && !m.alt && !m.platform && !m.shift
                                && event.keystroke.key.as_str() == "tab"
                            {
                                if completion_enabled
                                    && (comp_open_for_keys || has_comp_candidates)
                                {
                                    on_accept_completion_key(window, cx);
                                }
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if m.alt && !m.control && !m.platform && !m.shift {
                                match event.keystroke.key.as_str() {
                                    "up" => {
                                        on_select_adj_block(-1, cx);
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "down" => {
                                        on_select_adj_block(1, cx);
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "enter" => {
                                        on_toggle_sel_block(cx);
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "r" => {
                                        on_rerun_sel_block(cx);
                                        cx.stop_propagation();
                                        return;
                                    }
                                    "c" => {
                                        on_copy_sel_block(cx);
                                        cx.stop_propagation();
                                        return;
                                    }
                                    _ => {}
                                }
                            }
                            let is_copy_chord = if cfg!(target_os = "macos") {
                                m.platform && !m.control && !m.alt && !m.shift
                            } else {
                                m.control && !m.platform && !m.alt && !m.shift
                            };
                            if is_copy_chord
                                && event.keystroke.key.as_str() == "c"
                                && has_output_sel
                                && input_for_keys.read(cx).value().is_empty()
                                && on_copy_selection_key(cx)
                            {
                                cx.stop_propagation();
                                return;
                            }
                            if m.control && !m.alt && !m.platform && !m.shift {
                                match event.keystroke.key.as_str() {
                                    "c" => {
                                        let empty = input_for_keys.read(cx).value().is_empty();
                                        if empty || has_running {
                                            on_interrupt_key(cx);
                                            cx.stop_propagation();
                                        }
                                    }
                                    "l" => {
                                        on_clear_key(window, cx);
                                        cx.stop_propagation();
                                    }
                                    _ => {}
                                }
                            }
                        })
                        .child(
                            div()
                                .pt(px(2.0))
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(if pane_active {
                                    focus_accent
                                } else {
                                    text_muted()
                                }))
                                .flex_shrink_0()
                                .child("❯"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .font_family(mono_family.clone())
                                .child(
                                    Textarea::new(input_state)
                                        .appearance(false)
                                        .bordered(false)
                                        .with_size(Size::Small),
                                ),
                        )
                        .child(
                            div()
                                .id(run_id.clone())
                                .size(px(24.0))
                                .rounded(RADIUS_MD)
                                .bg(run_rest_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .with_transition(run_id)
                                .on_hover(move |hovered, w, cx| {
                                    if let Some(t) = &run_tooltip {
                                        if *hovered {
                                            t.update(cx, |ctrl, cx| {
                                                ctrl.show(
                                                    run_label.clone(),
                                                    w.mouse_position(),
                                                    cx,
                                                );
                                            });
                                        } else {
                                            t.update(cx, |ctrl, cx| ctrl.hide(cx));
                                        }
                                    }
                                })
                                .on_click(move |_e, window, cx| {
                                    if let Some(t) = &run_tooltip_click {
                                        t.update(cx, |ctrl, cx| ctrl.dismiss(cx));
                                    }
                                    on_submit(window, cx);
                                })
                                .transition_on_hover(
                                    duration_fast(),
                                    EASE_STANDARD,
                                    move |hovered, el| {
                                        if *hovered {
                                            el.bg(run_hover_bg)
                                        } else {
                                            el.bg(run_rest_bg)
                                        }
                                    },
                                )
                                .child(
                                    svg()
                                        .path("icons/send-horizontal.svg")
                                        .size(px(12.5))
                                        .text_color(rgb(input_border_focused())),
                                ),
                        ),
                ),
        );

    let p = transition_p.clamp(0.0, 1.0);
    let blocks_wrap = if p < 0.999 {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .top(px((1.0 - p) * 8.0))
            .child(blocks_body)
            .into_any_element()
    } else {
        blocks_body
    };
    let composer_wrap = div()
        .relative()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .when(p < 0.999, |el| el.top(px((1.0 - p) * 14.0)))
        .when_some(comp_popup, |el, popup| el.child(popup))
        .child(composer)
        .into_any_element();

    div()
        .size_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(canvas_bg)
        .overflow_hidden()
        .when(p < 0.999, |el| el.opacity(p))
        .child(blocks_wrap)
        .child(composer_wrap)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_command_block(
    pane_id: u64,
    block: &CommandBlock,
    select_p: f32,
    multi_pane: bool,
    pane_active: bool,
    block_sel: Option<&BlockOutputSelection>,
    mono_family: &str,
    font_size: Pixels,
    tooltip: Option<Entity<TooltipController>>,
    callbacks: &BlocksRenderCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let block_id = block.id;
    let accent = match block.status {
        BlockStatus::Running => input_border_focused(),
        BlockStatus::Success => term_green(),
        BlockStatus::Failed(_) => term_red(),
        BlockStatus::Done => border(),
    };
    let stripe_color = match block.status {
        BlockStatus::Done => rgba((border() << 8) | if pane_active { 0x66 } else { 0x38 }),
        _ => rgba((accent << 8) | if pane_active { 0xD8 } else { 0x70 }),
    };
    let rest_border: Hsla = if pane_active {
        rgba((border() << 8) | 0x80).into()
    } else {
        rgba((border() << 8) | 0x4A).into()
    };
    let selected_border: Hsla = rgba((input_border_focused() << 8) | 0xCC).into();
    let rest_bg: Hsla = if pane_active {
        rgba((command_bg() << 8) | 0xC8).into()
    } else {
        rgba((command_bg() << 8) | 0x80).into()
    };
    let selected_bg: Hsla = rgba((command_bg() << 8) | 0xF0).into();
    let card_border_color = lerp_hsla(rest_border, selected_border, select_p);
    let card_bg_color = lerp_hsla(rest_bg, selected_bg, select_p);
    let header_rest_bg = rgba((surface_hover() << 8) | if pane_active { 0x30 } else { 0x1C });
    let header_hover_bg = rgba((surface_hover() << 8) | 0x66);
    let card_px = if multi_pane { px(10.0) } else { px(12.0) };

    // Smooth expand/collapse presence (drives both output morph and subtle
    // leading chevron rotation 0° → 90°).
    let expand_sample = Presence::new(
        ElementId::Name(format!("blocks-expand-{pane_id}-{block_id}").into()),
        !block.collapsed,
        duration_moderate(),
        EASE_FLUID,
    )
    .sample(window, cx);
    let expand_p = expand_sample.progress;

    let status_chip: Option<AnyElement> = match block.status {
        BlockStatus::Running => Some(
            div()
                .px_1p5()
                .py_0p5()
                .rounded(RADIUS_SM)
                .bg(rgba((input_border_focused() << 8) | 0x20))
                .text_size(px(10.0))
                .text_color(rgb(input_border_focused()))
                .child(t!("terminal.blocks_running").to_string())
                .into_any_element(),
        ),
        BlockStatus::Success => Some(
            div()
                .px_1p5()
                .py_0p5()
                .rounded(RADIUS_SM)
                .bg(rgba((term_green() << 8) | 0x20))
                .text_size(px(10.0))
                .text_color(rgb(term_green()))
                .child("✓ 0")
                .into_any_element(),
        ),
        BlockStatus::Failed(code) => Some(
            div()
                .px_1p5()
                .py_0p5()
                .rounded(RADIUS_SM)
                .bg(rgba((term_red() << 8) | 0x24))
                .text_size(px(10.0))
                .text_color(rgb(term_red()))
                .child(format!("✗ {code}"))
                .into_any_element(),
        ),
        BlockStatus::Done => None,
    };

    let cmd_for_copy = block.command.clone();
    let cmd_for_rerun = block.command.clone();
    let out_for_copy = block.plain_output();
    let on_copy_cmd = callbacks.on_copy_command.clone();
    let on_copy_out = callbacks.on_copy_output.clone();
    let on_rerun = callbacks.on_rerun.clone();
    let on_toggle_collapse = callbacks.on_toggle_collapse.clone();
    let on_select = callbacks.on_select_block.clone();
    let on_select_header = callbacks.on_select_block.clone();
    let on_output_selection = callbacks.on_output_selection.clone();

    let total_lines = block.lines.len();
    let truncated_count = total_lines.saturating_sub(MAX_RENDERED_LINES_PER_BLOCK);
    let visible_lines = if truncated_count > 0 {
        &block.lines[truncated_count..]
    } else {
        &block.lines[..]
    };

    const COLLAPSED_SUMMARY_H: f32 = 28.0;
    let line_h = f32::from(font_size) * 1.38;
    let estimated_content_h = if visible_lines.is_empty() {
        COLLAPSED_SUMMARY_H
    } else {
        let extra = if truncated_count > 0 { 20.0 } else { 0.0 };
        (visible_lines.len() as f32 * line_h + 16.0 + extra)
            .clamp(COLLAPSED_SUMMARY_H, 1200.0)
    };

    let collapsed_summary = |opacity: f32| {
        div()
            .w_full()
            .min_w_0()
            .h(px(COLLAPSED_SUMMARY_H))
            .px_3()
            .flex()
            .items_center()
            .text_size(px(11.0))
            .text_color(rgb(text_muted()))
            .opacity(opacity)
            .truncate()
            .child(t!("terminal.blocks_lines_hidden", count = total_lines).to_string())
    };

    let output_area: AnyElement = if !expand_sample.is_mounted() {
        collapsed_summary(1.0).into_any_element()
    } else {
        let inner_output: AnyElement = if block.lines.is_empty() {
            let label = if block.status == BlockStatus::Running {
                "…".to_string()
            } else {
                t!("terminal.blocks_no_output").to_string()
            };
            div()
                .w_full()
                .min_w_0()
                .h(px(COLLAPSED_SUMMARY_H))
                .px_3()
                .flex()
                .items_center()
                .text_size(px(11.0))
                .text_color(rgb(text_muted()))
                .child(label)
                .into_any_element()
        } else {
            let selection_bg: Hsla = rgba((input_border_focused() << 8) | 0x55).into();
            let sel_range = block_sel
                .filter(|s| !s.is_empty())
                .map(BlockOutputSelection::range);
            let is_dragging = block_sel.is_some_and(|s| s.dragging);

            let (full_text, highlights) =
                build_selectable_ansi_text(visible_lines, sel_range, selection_bg);
            let styled = StyledText::new(full_text.clone()).with_highlights(highlights);

            let selectable = BlockSelectableOutput {
                block_id,
                text: full_text,
                styled,
                dragging: is_dragging,
                on_selection: on_output_selection,
            };

            let mut box_el = div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .px(card_px)
                .py(if multi_pane { px(6.0) } else { px(8.0) })
                .flex()
                .flex_col()
                .font_family(mono_family.to_string())
                .text_size(font_size)
                .line_height(font_size * 1.38)
                .text_color(rgb(term_fg()));

            if truncated_count > 0 {
                box_el = box_el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pb_1()
                        .text_size(px(11.0))
                        .text_color(rgb(text_muted()))
                        .truncate()
                        .child(
                            t!("terminal.blocks_truncated", count = truncated_count).to_string(),
                        ),
                );
            }

            box_el.child(selectable).into_any_element()
        };

        if expand_p >= 0.999 {
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .child(inner_output)
                .into_any_element()
        } else {
            let target_h =
                COLLAPSED_SUMMARY_H + (estimated_content_h - COLLAPSED_SUMMARY_H) * expand_p;
            let content_opacity = ((expand_p - 0.15) / 0.85).clamp(0.0, 1.0);
            let summary_opacity = ((0.55 - expand_p) / 0.55).clamp(0.0, 1.0);

            div()
                .relative()
                .w_full()
                .min_w_0()
                .min_h(px(COLLAPSED_SUMMARY_H))
                .max_h(px(target_h))
                .overflow_hidden()
                .child(
                    div()
                        .relative()
                        .w_full()
                        .min_w_0()
                        .top(px((1.0 - expand_p) * -4.0))
                        .opacity(content_opacity)
                        .child(inner_output),
                )
                .when(summary_opacity > 0.001, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top_0()
                            .child(collapsed_summary(summary_opacity)),
                    )
                })
                .into_any_element()
        }
    };

    let block_elem_id = ElementId::Name(format!("blocks-block-{pane_id}-{block_id}").into());
    let header_elem_id = ElementId::Name(format!("blocks-header-{pane_id}-{block_id}").into());

    div()
        .id(block_elem_id)
        .w_full()
        .min_w_0()
        .rounded(RADIUS_LG)
        .bg(card_bg_color)
        .border_1()
        .border_color(card_border_color)
        .overflow_hidden()
        .flex()
        .flex_row()
        .on_mouse_down(MouseButton::Left, move |_e, _w, cx| {
            on_select(block_id, cx);
        })
        // Left status accent stripe (sleek 2px)
        .child(div().w(px(2.0)).flex_shrink_0().bg(stripe_color))
        // Main block column (header + output)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .flex_col()
                // Header bar: clicking anywhere on the header (outside the
                // action buttons) toggles expand/collapse directly.
                .child(
                    div()
                        .id(header_elem_id.clone())
                        .w_full()
                        .min_w_0()
                        .px(card_px)
                        .py(if multi_pane { px(5.0) } else { px(6.0) })
                        .border_b_1()
                        .border_color(rgba((border() << 8) | 0x42))
                        .bg(header_rest_bg)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .with_transition(header_elem_id)
                        .on_click(move |_e, _w, cx| {
                            cx.stop_propagation();
                            on_select_header(block_id, cx);
                            on_toggle_collapse(block_id, cx);
                        })
                        .transition_on_hover(
                            duration_fast(),
                            EASE_STANDARD,
                            move |hovered, el| {
                                if *hovered {
                                    el.bg(header_hover_bg)
                                } else {
                                    el.bg(header_rest_bg)
                                }
                            },
                        )
                        // Left: passive rotating chevron indicator + prompt glyph + command
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .child(
                                    svg()
                                        .path("icons/chevron-right.svg")
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(rgba((text_muted() << 8) | 0xBB))
                                        .with_transformation(Transformation::rotate(radians(
                                            expand_p * std::f32::consts::FRAC_PI_2,
                                        ))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(accent))
                                        .flex_shrink_0()
                                        .child("❯"),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .font_family(mono_family.to_string())
                                        .text_size(font_size)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(text_primary()))
                                        .truncate()
                                        .child(block.command.clone()),
                                ),
                        )
                        // Right: metadata + action buttons (with semantic hover colors)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .flex_shrink_0()
                                .when(!block.cwd.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .max_w(px(120.0))
                                            .min_w_0()
                                            .text_size(px(10.5))
                                            .text_color(rgb(text_muted()))
                                            .truncate()
                                            .child(block.cwd.clone()),
                                    )
                                })
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(text_muted()))
                                        .child(block.duration_label()),
                                )
                                .when_some(status_chip, |el, chip| el.child(chip))
                                .child(block_action_icon(
                                    ElementId::Name(
                                        format!("blocks-copy-cmd-{pane_id}-{block_id}").into(),
                                    ),
                                    "icons/copy.svg",
                                    input_border_focused(),
                                    t!("terminal.blocks_copy_cmd").to_string(),
                                    tooltip.clone(),
                                    move |_w, cx| on_copy_cmd(cmd_for_copy.clone(), cx),
                                ))
                                .child(block_action_icon(
                                    ElementId::Name(
                                        format!("blocks-copy-out-{pane_id}-{block_id}").into(),
                                    ),
                                    "icons/clipboard-copy.svg",
                                    term_cyan(),
                                    t!("terminal.blocks_copy_output").to_string(),
                                    tooltip.clone(),
                                    move |_w, cx| on_copy_out(out_for_copy.clone(), cx),
                                ))
                                .child(block_action_icon(
                                    ElementId::Name(
                                        format!("blocks-rerun-{pane_id}-{block_id}").into(),
                                    ),
                                    "icons/play.svg",
                                    term_green(),
                                    t!("terminal.blocks_rerun").to_string(),
                                    tooltip,
                                    move |_w, cx| on_rerun(cmd_for_rerun.clone(), cx),
                                )),
                        ),
                )
                .child(output_area),
        )
}

// ---------------------------------------------------------------------------
// Selectable ANSI output element
// ---------------------------------------------------------------------------

/// Build one multi-line `SharedString` + sorted non-overlapping `HighlightStyle`
/// runs from ANSI `BlockLine`s, overlaying `selection_bg` onto `sel_range`.
fn build_selectable_ansi_text(
    lines: &[BlockLine],
    sel_range: Option<Range<usize>>,
    selection_bg: Hsla,
) -> (SharedString, Vec<(Range<usize>, HighlightStyle)>) {
    let mut text = String::new();
    let mut raw_runs: Vec<(Range<usize>, HighlightStyle)> = Vec::new();

    for (line_idx, line) in lines.iter().enumerate() {
        if line_idx > 0 {
            text.push('\n');
        }
        if line.spans.is_empty() {
            // Keep blank lines visible in `StyledText` so line count and
            // vertical rhythm match the terminal output.
            text.push(' ');
            continue;
        }
        for span in &line.spans {
            let chunk = preserve_indent_spaces(&span.text);
            if chunk.is_empty() {
                continue;
            }
            let start = text.len();
            text.push_str(&chunk);
            let end = text.len();
            raw_runs.push((
                start..end,
                HighlightStyle {
                    color: Some(rgb(span.fg).into()),
                    background_color: span.bg.map(|b| rgb(b).into()),
                    font_weight: span.bold.then_some(FontWeight::BOLD),
                    font_style: span.italic.then_some(FontStyle::Italic),
                    underline: span.underline.then(|| UnderlineStyle {
                        thickness: px(1.0),
                        color: None,
                        wavy: false,
                    }),
                    ..Default::default()
                },
            ));
        }
    }

    let Some(sel) = sel_range.filter(|r| r.start < r.end) else {
        return (SharedString::from(text), raw_runs);
    };

    // Split runs cleanly around `sel` so every character in `sel` gets
    // `selection_bg` while keeping its ANSI foreground / bold / italic styling.
    let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(raw_runs.len() + 4);
    let mut cursor = 0usize;

    let push_gap = |merged: &mut Vec<(Range<usize>, HighlightStyle)>,
                    gap_start: usize,
                    gap_end: usize| {
        if gap_start >= gap_end {
            return;
        }
        let ov_start = gap_start.max(sel.start);
        let ov_end = gap_end.min(sel.end);
        if ov_start < ov_end {
            merged.push((
                ov_start..ov_end,
                HighlightStyle {
                    background_color: Some(selection_bg),
                    ..Default::default()
                },
            ));
        }
    };

    for (range, style) in raw_runs {
        if range.start > cursor {
            push_gap(&mut merged, cursor, range.start);
        }
        if range.end <= sel.start || range.start >= sel.end {
            merged.push((range.clone(), style));
        } else {
            if range.start < sel.start {
                merged.push((range.start..sel.start, style));
            }
            let ov_start = range.start.max(sel.start);
            let ov_end = range.end.min(sel.end);
            if ov_start < ov_end {
                let mut selected_style = style;
                selected_style.background_color = Some(selection_bg);
                merged.push((ov_start..ov_end, selected_style));
            }
            if sel.end < range.end {
                merged.push((sel.end..range.end, style));
            }
        }
        cursor = range.end;
    }
    if cursor < text.len() {
        push_gap(&mut merged, cursor, text.len());
    }

    (SharedString::from(text), merged)
}

fn word_bounds_at(text: &str, idx: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let idx = idx.min(text.len());
    let mut snapped = idx;
    while snapped > 0 && !text.is_char_boundary(snapped) {
        snapped -= 1;
    }
    let is_word = |c: char| !c.is_whitespace() && c != '\u{00A0}';

    let mut start = snapped;
    for (pos, ch) in text[..snapped].char_indices().rev() {
        if is_word(ch) {
            start = pos;
        } else {
            break;
        }
    }
    let mut end = snapped;
    for (rel, ch) in text[snapped..].char_indices() {
        if is_word(ch) {
            end = snapped + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    (start, end)
}

fn line_bounds_at(text: &str, idx: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let mut snapped = idx.min(text.len());
    while snapped > 0 && !text.is_char_boundary(snapped) {
        snapped -= 1;
    }
    let start = text[..snapped].rfind('\n').map_or(0, |p| p + 1);
    let end = text[snapped..]
        .find('\n')
        .map_or(text.len(), |rel| snapped + rel);
    (start, end)
}

/// Custom GPUI element wrapping [`StyledText`] with native mouse drag,
/// double-click word, and triple-click line selection + I-beam cursor.
struct BlockSelectableOutput {
    block_id: u64,
    text: SharedString,
    styled: StyledText,
    dragging: bool,
    on_selection: Rc<dyn Fn(BlockOutputSelEvent, &mut Window, &mut App)>,
}

impl Element for BlockSelectableOutput {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (layout_id, _) = self.styled.request_layout(id, inspector_id, window, cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.styled
            .prepaint(id, inspector_id, bounds, &mut (), window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.set_cursor_style(CursorStyle::IBeam, hitbox);
        self.styled
            .paint(id, inspector_id, bounds, &mut (), &mut (), window, cx);

        let layout = self.styled.layout().clone();
        let text = self.text.clone();
        let block_id = self.block_id;
        let dragging = self.dragging;

        // Left mouse-down inside this output block starts drag / word / line selection.
        let hitbox_down = hitbox.clone();
        let layout_down = layout.clone();
        let text_down = text.clone();
        let cb_down = self.on_selection.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            if !hitbox_down.is_hovered(window) {
                return;
            }
            let idx = layout_down
                .index_for_position(event.position)
                .unwrap_or_else(|i| i)
                .min(text_down.len());
            let (anchor, head, start_drag) = match event.click_count {
                2 => {
                    let (a, b) = word_bounds_at(text_down.as_ref(), idx);
                    (a, b, false)
                }
                3.. => {
                    let (a, b) = line_bounds_at(text_down.as_ref(), idx);
                    (a, b, false)
                }
                _ => (idx, idx, true),
            };
            cx.stop_propagation();
            cb_down(
                BlockOutputSelEvent::Begin {
                    block_id,
                    anchor,
                    head,
                    dragging: start_drag,
                    text: text_down.clone(),
                },
                window,
                cx,
            );
        });

        if dragging {
            let layout_move = layout;
            let text_len = text.len();
            let cb_move = self.on_selection.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.pressed_button != Some(MouseButton::Left)
                {
                    return;
                }
                let idx = layout_move
                    .index_for_position(event.position)
                    .unwrap_or_else(|i| i)
                    .min(text_len);
                cb_move(BlockOutputSelEvent::Drag { block_id, head: idx }, window, cx);
            });

            let cb_up = self.on_selection.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                cb_up(BlockOutputSelEvent::End { block_id }, window, cx);
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Semantic tinted action icon button (matches CrabPort PanelIconButton style)
// ---------------------------------------------------------------------------

#[derive(IntoElement)]
struct BlocksActionButton {
    id: ElementId,
    icon: &'static str,
    hover_color: u32,
    tooltip_text: String,
    tooltip: Option<Entity<TooltipController>>,
    on_click: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl RenderOnce for BlocksActionButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover_key = ElementId::NamedChild(self.id.clone().into(), "__blocks_btn_hover".into());
        let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx);
        let view_id = window.current_view();

        let color_key = ElementId::NamedChild(self.id.clone().into(), "__blocks_btn_col".into());
        let hover_t = Presence::new(color_key, is_hovered, duration_base(), EASE_STANDARD)
            .sample(window, cx)
            .progress;

        let rest_hsla: Hsla = rgb(text_muted() & 0x00FF_FFFF).into();
        let hover_hsla: Hsla = rgb(self.hover_color & 0x00FF_FFFF).into();
        let icon_color = lerp_hsla(rest_hsla, hover_hsla, hover_t);
        let bg_color = Hsla {
            a: 0.16 * hover_t,
            ..hover_hsla
        };

        let tooltip = self.tooltip;
        let tooltip_click = tooltip.clone();
        let tooltip_text = self.tooltip_text;
        let on_click = self.on_click;

        div()
            .id(self.id)
            .size(px(20.0))
            .rounded(RADIUS_SM)
            .bg(bg_color)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                cx.stop_propagation();
            })
            .on_hover(move |hovered, w, cx| {
                hover_state.update(cx, |v, _| *v = *hovered);
                cx.notify(view_id);
                if let Some(t) = &tooltip {
                    if *hovered {
                        t.update(cx, |ctrl, cx| {
                            ctrl.show(tooltip_text.clone(), w.mouse_position(), cx);
                        });
                    } else {
                        t.update(cx, |ctrl, cx| ctrl.hide(cx));
                    }
                }
            })
            .on_click(move |_e, w, cx| {
                cx.stop_propagation();
                if let Some(t) = &tooltip_click {
                    t.update(cx, |ctrl, cx| ctrl.dismiss(cx));
                }
                on_click(w, cx);
            })
            .child(svg().path(self.icon).size(px(12.0)).text_color(icon_color))
    }
}

fn block_action_icon(
    id: ElementId,
    icon: &'static str,
    hover_color: u32,
    tooltip_text: String,
    tooltip: Option<Entity<TooltipController>>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    BlocksActionButton {
        id,
        icon,
        hover_color,
        tooltip_text,
        tooltip,
        on_click: Rc::new(on_click),
    }
}
