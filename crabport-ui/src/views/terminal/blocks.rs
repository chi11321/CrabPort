//! GPUI presentation layer for Blocks-style command-block mode.
//!
//! All headless state, prompt/CWD parsing, command completion, and AI bridge
//! logic live in the standalone [`crabport_blocks`] crate; this module wraps
//! [`BlockEngine`] + [`CompletionEngine`] with GPUI input, scroll, selectable
//! ANSI output, tooltips, and declarative animations.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use crabport_terminal::terminal::TerminalSession;
pub use crabport_blocks::{
    AvailableCommands, BlockAiBridge, BlockAiSummary, BlockEngine, BlockEnginePrefs, BlockKind,
    BlockLine, BlockSlashCommand, BlockSpan, BlockStatus, BlockSyncMsg, CommandBlock,
    CompletionContext, CompletionEngine, CompletionItem, CompletionKind, LinkDetectContext,
    OutputLink, OutputLinkTarget, PendingExternalBlock, RemoteEntryHint, SLASH_COMMANDS,
    SlashCommandSpec, SnippetHint, build_remote_commands_probe, build_remote_ls_command,
    detect_output_links, extract_command_after_prompt, extract_unexecuted_prompt_command,
    link_at_offset, local_available_commands, parse_ls_1ap_output, parse_remote_commands_output,
    parse_slash_command, preserve_indent_spaces, strip_agent_trigger,
};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::preset::reveal::Reveal;
use gpui_animation::track::{MotionScalar, lerp_hsla};
use gpui_component::input::{
    Enter, Escape, IndentInline, InputEvent, InputState, MoveDown, MoveRight, MoveUp, Search,
    Textarea, TextareaState,
};
use gpui_component::{Sizable, Size};
use crabport_core::t;

use crate::color::*;
use crate::components::button::Button;
use crate::components::dropdown::Dropdown;
use crate::components::scroll::ScrollView;
use crate::components::tabs::{TabPane, Tabs};
use crate::components::tooltip::TooltipController;
use crate::views::panel::ai::{cached_model_catalog, picker_prefix};
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_LG, RADIUS_SM, SPRING_POPOVER, duration_base,
    duration_fast, duration_moderate, duration_popover, duration_slower,
};
use crate::views::terminal::color::ansi_color_to_rgb;
use crate::views::terminal::fonts::{font_family, palette};

/// Restrained dusty-pink accent used exclusively for Agent-related controls
/// and identity badges so structural chrome stays clean neutral elevation.
pub(crate) const AGENT_PINK: u32 = 0xe879a8;

/// Compute the viewport-relative Y offset (px from the top of `blocks_wrap`)
/// for the floating per-block `Ctrl+F` search bar.
///
/// While the target block's output top is inside the viewport, the bar rides
/// naturally at the block's top-right corner. Once the block's top scrolls
/// above the viewport (e.g. while reading or filtering a tall block), it pins
/// cleanly at the top of the visible viewport so it stays reachable.
fn compute_sticky_search_top(
    block_top_y: f32,
    block_bottom_y: f32,
    header_h: f32,
    scroll_top: f32,
    viewport_h: f32,
    multi_pane: bool,
) -> f32 {
    const SEARCH_BAR_H: f32 = 34.0;
    let sticky_min_y: f32 = if multi_pane { 42.0 } else { 14.0 };
    let natural_y = block_top_y + header_h - scroll_top + 10.0;
    let max_in_block = block_bottom_y - scroll_top - SEARCH_BAR_H - 8.0;
    let eff_vh = if viewport_h > 1.0 { viewport_h } else { 600.0 };
    let viewport_max_y = (eff_vh - SEARCH_BAR_H - 10.0).max(sticky_min_y);
    if max_in_block >= sticky_min_y {
        natural_y.clamp(sticky_min_y, max_in_block.min(viewport_max_y))
    } else {
        sticky_min_y
    }
}

/// Blocks exceeding this line count switch to outer-scroll-driven virtualized
/// line-slice rendering so arbitrary multi-thousand-line outputs stay 120fps
/// without hiding or truncating lines.
const VIRTUAL_LINE_THRESHOLD: usize = 120;
/// Line-window quantization step so small pixel scrolls reuse the cached
/// `StyledText`, ANSI highlight runs, and link scan results.
const VIRTUAL_LINE_CHUNK: usize = 32;
const BLOCKS_TOP_PAD_SINGLE: f32 = 12.0;
const BLOCKS_TOP_PAD_MULTI: f32 = 34.0;
const BLOCKS_TOP_PAD_SEARCH: f32 = 42.0;
/// Overscan margin (px) above and below the scroll viewport for virtualized
/// block rendering so fast wheel/trackpad scrolling never shows blank flashes.
const VIRTUAL_OVERSCAN_PX: f32 = 420.0;
const COLLAPSED_SUMMARY_H: f32 = 28.0;
/// Minimum height (px) reserved for an expanded block's output area so an
/// inline per-block search bar fits cleanly without clipping even on short or
/// empty-output blocks.
const MIN_EXPANDED_OUTPUT_H: f32 = 44.0;
/// Minimum height (px) of a block's output area while its inline search bar is
/// open (gives room for the 28px bar + top clearance + at least one row).
const MIN_SEARCH_OUTPUT_H: f32 = 60.0;

/// One search match inside a Blocks command block's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSearchHit {
    pub block_id: u64,
    pub line_idx: usize,
    /// 0-based line index within the block's currently displayed lines
    /// (matches `line_idx` when not filtering, or the filtered row index when
    /// `filter_only` is enabled).
    pub display_line_idx: usize,
    /// 0-based occurrence index inside the rendered output text of `block_id`.
    pub occ_in_block: usize,
}

/// Active per-block search & filter parameters passed into [`render_blocks_view`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BlocksSearchState<'a> {
    /// Specific block id currently being searched (`None` when search is closed).
    pub target_block_id: Option<u64>,
    pub query: &'a str,
    pub filter_only: bool,
    /// `(block_id, occ_in_block)` of the currently active match.
    pub active_hit: Option<(u64, usize)>,
}

/// Cached measured height of one rendered block card for viewport virtualization.
#[derive(Clone, Copy, Debug)]
struct MeasuredBlockHeight {
    output_rev: u64,
    collapsed: bool,
    filter_active: bool,
    search_open: bool,
    height: f32,
}

/// Find all case-insensitive occurrences of `query` inside `text`, treating
/// `\u{00A0}` (non-breaking indentation spaces from `preserve_indent_spaces`)
/// as equal to ASCII `' '`. Returns sorted, non-overlapping UTF-8 byte ranges.
pub fn find_case_insensitive_ranges(text: &str, query: &str) -> Vec<Range<usize>> {
    if text.is_empty() || query.is_empty() {
        return Vec::new();
    }
    let norm_char = |c: char| -> char {
        if c == '\u{00A0}' { ' ' } else { c }
    };
    let needle: Vec<char> = query
        .chars()
        .flat_map(|c| norm_char(c).to_lowercase())
        .collect();
    if needle.is_empty() {
        return Vec::new();
    }

    // Flatten `text` into lowercase chars while recording each char's exact
    // originating UTF-8 byte span `(start, end)` in `text`.
    let mut hay_chars: Vec<char> = Vec::with_capacity(text.len());
    let mut hay_spans: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (byte_idx, ch) in text.char_indices() {
        let byte_end = byte_idx + ch.len_utf8();
        for lc in norm_char(ch).to_lowercase() {
            hay_chars.push(lc);
            hay_spans.push((byte_idx, byte_end));
        }
    }

    let n_len = needle.len();
    if hay_chars.len() < n_len {
        return Vec::new();
    }

    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i + n_len <= hay_chars.len() {
        if hay_chars[i..i + n_len] == needle[..] {
            let start = hay_spans[i].0;
            let end = hay_spans[i + n_len - 1].1;
            if start < end {
                ranges.push(start..end);
            }
            i += n_len;
        } else {
            i += 1;
        }
    }
    ranges
}

/// True when `line` contains at least one case-insensitive match for `query`.
fn line_matches_query(line: &BlockLine, query: &str) -> bool {
    let plain = line.plain_text();
    !find_case_insensitive_ranges(&plain, query).is_empty()
}

/// Compute all search hits across `blocks` for `query`.
///
/// Scans **every** captured line in each block without truncation — both in
/// full-output mode and in filter-only mode.
pub fn compute_block_search_hits(
    blocks: &[CommandBlock],
    query: &str,
    filter_only: bool,
) -> Vec<BlockSearchHit> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for block in blocks {
        let mut occ_in_block = 0usize;
        if filter_only {
            let mut matched_lines = 0usize;
            for (line_idx, line) in block.lines.iter().enumerate() {
                let plain = line.plain_text();
                let ranges = find_case_insensitive_ranges(&plain, query);
                if ranges.is_empty() {
                    continue;
                }
                let display_line_idx = matched_lines;
                matched_lines += 1;
                for _ in ranges {
                    hits.push(BlockSearchHit {
                        block_id: block.id,
                        line_idx,
                        display_line_idx,
                        occ_in_block,
                    });
                    occ_in_block += 1;
                }
            }
        } else {
            for (line_idx, line) in block.lines.iter().enumerate() {
                let plain = line.plain_text();
                let ranges = find_case_insensitive_ranges(&plain, query);
                for _ in ranges {
                    hits.push(BlockSearchHit {
                        block_id: block.id,
                        line_idx,
                        display_line_idx: line_idx,
                        occ_in_block,
                    });
                    occ_in_block += 1;
                }
            }
        }
    }
    hits
}

/// Estimate terminal display columns of one `BlockLine` (wide/CJK codepoints
/// count as 2 columns, combining/control chars as 0, others as 1) so line
/// wrapping height estimates stay accurate for virtualized scrolling.
fn estimate_line_display_cols(line: &BlockLine) -> usize {
    let mut cols = 0usize;
    for span in &line.spans {
        for ch in span.text.chars() {
            if ch.is_control() {
                continue;
            }
            let cp = ch as u32;
            let wide = matches!(
                cp,
                0x1100..=0x115F
                    | 0x2E80..=0x303E
                    | 0x3041..=0x33FF
                    | 0x3400..=0x4DBF
                    | 0x4E00..=0xA4CF
                    | 0xAC00..=0xD7A3
                    | 0xF900..=0xFAFF
                    | 0xFE10..=0xFE6F
                    | 0xFF01..=0xFF60
                    | 0xFFE0..=0xFFE6
                    | 0x1F300..=0x1FAFF
                    | 0x20000..=0x3FFFF
            );
            cols += if wide { 2 } else { 1 };
        }
    }
    cols.max(1)
}

/// Build cumulative visual Y offsets (length `lines.len() + 1`) for virtualized
/// line-slice rendering of a tall command block.
fn build_line_y_offsets(lines: &[&BlockLine], wrap_cols: usize, line_h: f32) -> Vec<f32> {
    let wrap_cols = wrap_cols.max(16);
    let mut offsets = Vec::with_capacity(lines.len() + 1);
    let mut y = 0.0f32;
    offsets.push(0.0);
    for line in lines {
        let visual_rows = estimate_line_display_cols(line).div_ceil(wrap_cols).max(1);
        y += visual_rows as f32 * line_h;
        offsets.push(y);
    }
    offsets
}

/// Compute the quantized `[vis_start..vis_end)` line slice overlapping
/// `[rel_top, rel_bottom]` inside a virtualized block whose cumulative line Y
/// offsets are `y_offsets`. Optionally keeps `pinned_range` mounted (e.g.
/// while the user is actively dragging a text selection).
fn compute_virtual_line_window(
    y_offsets: &[f32],
    rel_top: f32,
    rel_bottom: f32,
    pinned_range: Option<Range<usize>>,
) -> Range<usize> {
    let total_lines = y_offsets.len().saturating_sub(1);
    if total_lines == 0 {
        return 0..0;
    }
    if total_lines <= VIRTUAL_LINE_THRESHOLD {
        return 0..total_lines;
    }
    // First line whose bottom edge (`y_offsets[i + 1]`) reaches `rel_top`.
    let raw_start = y_offsets[1..]
        .partition_point(|&bottom| bottom < rel_top)
        .min(total_lines - 1);
    // First line whose top edge (`y_offsets[i]`) exceeds `rel_bottom`.
    let raw_end = y_offsets[..total_lines]
        .partition_point(|&top| top <= rel_bottom)
        .clamp(raw_start + 1, total_lines);

    let mut vis_start = (raw_start / VIRTUAL_LINE_CHUNK) * VIRTUAL_LINE_CHUNK;
    let mut vis_end = raw_end
        .div_ceil(VIRTUAL_LINE_CHUNK)
        .saturating_mul(VIRTUAL_LINE_CHUNK)
        .min(total_lines);

    if let Some(pin) = pinned_range {
        let pin_start = pin.start.min(total_lines.saturating_sub(1));
        let pin_end = pin.end.clamp(pin_start + 1, total_lines);
        vis_start = vis_start.min(pin_start);
        vis_end = vis_end.max(pin_end);
    }
    if vis_start >= vis_end {
        vis_start = vis_end.saturating_sub(1);
    }
    vis_start..vis_end
}

/// Active mouse text selection inside a single Blocks command block's output.
#[derive(Clone, Debug)]
pub struct BlockOutputSelection {
    pub block_id: u64,
    /// Display line slice (`vis_start..vis_end`) from which `text` was built,
    /// so virtualized scroll updates never misalign byte offsets.
    pub line_range: Range<usize>,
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
        line_range: Range<usize>,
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

/// Currently hovered clickable link inside one Blocks command block's output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoveredOutputLink {
    pub block_id: u64,
    pub range: Range<usize>,
    pub target: OutputLinkTarget,
}

/// Cached rendered output text, ANSI base highlight runs, and detected links
/// for one command block's active line slice so steady-state repaint frames
/// skip indent-space conversion, highlight building, and filesystem link scans.
struct CachedBlockOutput {
    output_rev: u64,
    vis_start: usize,
    vis_end: usize,
    is_local: bool,
    base_cwd: String,
    filter_key: String,
    full_text: SharedString,
    base_runs: Vec<(Range<usize>, HighlightStyle)>,
    links: Arc<Vec<OutputLink>>,
}

/// Cached per-line cumulative Y offsets for one tall command block so viewport
/// virtualization and jump-to-search-line stay O(log N) per frame.
struct CachedLineLayout {
    output_rev: u64,
    filter_key: String,
    wrap_cols: usize,
    line_h_tenths: u32,
    y_offsets: Vec<f32>,
}

/// True when the platform's link-click modifier (`⌘` on macOS, `Ctrl` on
/// Windows/Linux) is held without conflicting modifiers.
pub fn is_link_modifier(m: &Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        m.platform && !m.control && !m.alt
    } else {
        m.control && !m.platform && !m.alt
    }
}

/// Format a concise tooltip hint for a hovered block output link.
pub fn format_link_tooltip(target: &OutputLinkTarget) -> String {
    match target {
        OutputLinkTarget::LocalPath { path, is_dir } => {
            let display = path.to_string_lossy();
            if *is_dir {
                if cfg!(target_os = "macos") {
                    t!("terminal.blocks_link_open_dir_mac", target = display).to_string()
                } else {
                    t!("terminal.blocks_link_open_dir_other", target = display).to_string()
                }
            } else if cfg!(target_os = "macos") {
                t!("terminal.blocks_link_open_file_mac", target = display).to_string()
            } else {
                t!("terminal.blocks_link_open_file_other", target = display).to_string()
            }
        }
        OutputLinkTarget::Url(url) => {
            if cfg!(target_os = "macos") {
                t!("terminal.blocks_link_open_url_mac", target = url).to_string()
            } else {
                t!("terminal.blocks_link_open_url_other", target = url).to_string()
            }
        }
    }
}

/// Open a clicked block output link using the OS file manager (for directories),
/// system default application (for files), or browser (for HTTP(S) URLs).
pub fn open_output_link(target: &OutputLinkTarget, cx: &mut App) {
    match target {
        OutputLinkTarget::Url(url) => {
            cx.open_url(url);
        }
        OutputLinkTarget::LocalPath { path, .. } => {
            let Ok(_meta) = std::fs::metadata(path) else {
                tracing::warn!(path = %path.display(), "block output link target no longer exists");
                return;
            };
            #[cfg(target_os = "macos")]
            let spawn_res = std::process::Command::new("open").arg(path).spawn();

            #[cfg(target_os = "windows")]
            let spawn_res = {
                // `explorer.exe` opens directories in File Explorer and launches
                // files via their registered default application without spawning
                // a console window; normalize slashes so Explorer handles them reliably.
                let normalized = path.to_string_lossy().replace('/', "\\");
                std::process::Command::new("explorer").arg(normalized).spawn()
            };

            #[cfg(all(unix, not(target_os = "macos")))]
            let spawn_res = std::process::Command::new("xdg-open").arg(path).spawn();

            if let Err(err) = spawn_res {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to open block output link"
                );
            }
        }
    }
}

/// Block-type filter inside the bottom composer's Context Block selector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContextBlockFilter {
    #[default]
    All,
    /// Native terminal command blocks (shell output).
    Shell,
    /// Completed or prior inline `/agent` conversation blocks.
    Agent,
}

/// Per-pane Blocks Mode controller state stored inside [`super::TerminalView`].
pub struct BlocksState {
    pub engine: BlockEngine,
    pub completion: CompletionEngine,
    pub input_state: Option<Entity<TextareaState>>,
    pub scroll_handle: ScrollHandle,
    /// Scroll handle for the virtualized completion popup list.
    pub comp_scroll_handle: ScrollHandle,
    /// Active mouse text selection within a single Blocks block's output area.
    pub output_selection: Option<BlockOutputSelection>,
    /// Currently hovered clickable link inside a block's output, if any.
    pub hovered_link: Option<HoveredOutputLink>,
    /// Whether the link-click modifier (`⌘` on macOS, `Ctrl` on Win/Linux) is held.
    pub link_modifier_held: bool,
    /// Per-block inline `/agent` conversation entities keyed by `block.id`.
    pub agent_blocks: HashMap<u64, Entity<super::block_agent::BlockAgentView>>,
    /// When `true`, the bottom Blocks composer is in Agent Mode: inputs go
    /// straight into `active_agent_block_id` (creating one on the first send)
    /// until the user clicks the active Agent button to close Agent Mode.
    pub agent_mode: bool,
    /// Tracks whether `input_state`'s placeholder currently reflects Agent Mode
    /// so we only update `TextareaState::set_placeholder` on mode transitions.
    placeholder_is_agent: bool,
    /// The single `BlockKind::Agent` block currently receiving initial and
    /// follow-up inputs from the bottom composer while `agent_mode == true`.
    pub active_agent_block_id: Option<u64>,
    /// Ordered list of command block IDs selected in the bottom composer as
    /// explicit context for the next Agent prompt.
    pub agent_context_block_ids: Vec<u64>,
    /// Local files attached or pasted while in Agent Mode (rendered via the
    /// same `AttachedFilesState` helper as `AiPanel`; converted back to
    /// shell-quoted paths in the input box upon exiting Agent Mode).
    pub(crate) agent_attached_files: crate::views::panel::ai::AttachedFilesState,
    /// Whether the upward context-block selector popover above the composer is
    /// currently open.
    pub context_picker_open: bool,
    /// Active block-type filter inside the context-block selector popover.
    pub context_picker_filter: ContextBlockFilter,
    /// Whether the provider·model `Dropdown` in the bottom composer is open.
    pub model_combo_open: bool,
    /// Lazily created search input for the bottom composer's model dropdown.
    pub model_combo_search: Option<Entity<InputState>>,
    /// Cached fetched model lists per provider id for the bottom input picker.
    pub models_by_provider: HashMap<String, Vec<String>>,
    /// `"{provider_id}|{base_url}"` keys already fetched this session.
    pub model_fetch_attempts: HashSet<String>,
    /// Active `/models` fetches in flight for the bottom input picker.
    pub model_fetching_count: usize,
    /// Scroll handles for each tab pane (`All` / `Shell` / `Agent`) inside the
    /// upward context-block selector popover.
    pub context_scroll_handles: [ScrollHandle; 3],
    /// Tracks whether the context-block popover's `Tabs` group was mounted on
    /// the prior frame so closing cleanly resets its transition state.
    ctx_popup_was_mounted: bool,
    /// Snapshot of recently attached context chips (`(block_id, is_agent, cmd)`)
    /// kept alive while their inline `Reveal` / row `Presence` exit transitions
    /// finish smoothly.
    ctx_chip_snapshots: Vec<(u64, bool, String)>,
    /// Per-block cached text, ANSI runs, and link scan results keyed by `block.id`.
    output_render_cache: HashMap<u64, CachedBlockOutput>,
    /// Per-block cached cumulative line Y offsets for tall-block virtualization.
    line_layout_cache: HashMap<u64, CachedLineLayout>,
    /// Last measured inner width (px) of the Blocks feed container, used to
    /// estimate soft-wrapped visual row counts accurately.
    feed_content_width: Rc<RefCell<f32>>,
    /// Measured heights of rendered block cards for viewport virtualization.
    block_heights: Rc<RefCell<HashMap<u64, MeasuredBlockHeight>>>,
    /// Last rendered Y offset (px from scroll top) per displayed block id,
    /// enabling instant jump-to-block for Ctrl+F search even when off-screen.
    last_block_offsets: HashMap<u64, f32>,
    /// Last computed sticky Y offset (px from top of `blocks_wrap`) of the
    /// per-block `Ctrl+F` search bar so its smooth close collapse stays
    /// anchored in place after `target_block_id` clears.
    last_search_pinned_y: f32,
    /// Last header height + font line height used during render, for accurate
    /// line-level search scrolling.
    last_header_h: f32,
    last_line_h: f32,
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
    last_popup_rev: u64,
    last_popup_selected: usize,
    /// Spring-eased height (px) for item-count changes while the completion
    /// menu is open (matching `Dropdown`); snapped on open and held on close so
    /// open/close uses pure non-scaling `Popover` slide + fade.
    comp_menu_height: MotionScalar,
    pub(crate) comp_menu_was_open: bool,
}

impl Default for BlocksState {
    fn default() -> Self {
        Self::new()
    }
}

/// True when a `ScrollHandle` is pinned at (or within `28px` of) the bottom
/// edge — used by both Shell blocks and inline Agent blocks for AI-style
/// sticky auto-scrolling that pauses as soon as the user scrolls up.
pub(crate) fn is_scroll_handle_at_bottom(handle: &ScrollHandle) -> bool {
    let max_y = f32::from(handle.max_offset().y);
    if max_y <= 1.0 {
        return true;
    }
    let cur_y = (-f32::from(handle.offset().y)).max(0.0);
    (max_y - cur_y) <= 28.0
}

impl BlocksState {
    pub fn new() -> Self {
        let (models_by_provider, _) = cached_model_catalog();
        Self {
            engine: BlockEngine::new(),
            completion: CompletionEngine::new(),
            input_state: None,
            scroll_handle: ScrollHandle::new(),
            comp_scroll_handle: ScrollHandle::new(),
            output_selection: None,
            hovered_link: None,
            link_modifier_held: false,
            agent_blocks: HashMap::new(),
            agent_mode: false,
            placeholder_is_agent: false,
            active_agent_block_id: None,
            agent_context_block_ids: Vec::new(),
            agent_attached_files: crate::views::panel::ai::AttachedFilesState::default(),
            context_picker_open: false,
            context_picker_filter: ContextBlockFilter::All,
            model_combo_open: false,
            model_combo_search: None,
            models_by_provider,
            model_fetch_attempts: HashSet::new(),
            model_fetching_count: 0,
            context_scroll_handles: [ScrollHandle::new(), ScrollHandle::new(), ScrollHandle::new()],
            ctx_popup_was_mounted: false,
            ctx_chip_snapshots: Vec::new(),
            output_render_cache: HashMap::new(),
            line_layout_cache: HashMap::new(),
            feed_content_width: Rc::new(RefCell::new(0.0)),
            block_heights: Rc::new(RefCell::new(HashMap::new())),
            last_block_offsets: HashMap::new(),
            last_search_pinned_y: 14.0,
            last_header_h: 32.0,
            last_line_h: 18.0,
            suppress_auto_open_once: false,
            remote_available_commands: None,
            remote_commands_probe_started: false,
            top_pad: MotionScalar::new([BLOCKS_TOP_PAD_SINGLE]),
            composer_focus_anim: None,
            block_select_anims: HashMap::new(),
            last_popup_items: Vec::new(),
            last_popup_rev: u64::MAX,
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
        if self.engine.selected_block != block_id {
            self.engine.selected_block = block_id;
            self.engine.bump_snapshot_rev();
        }
    }

    pub fn detected_cwd(&self) -> Option<&str> {
        self.engine.detected_cwd.as_deref()
    }

    pub fn has_running_block(&self) -> bool {
        self.engine.has_running_block()
    }

    pub fn needs_settle_poll(&self) -> bool {
        self.engine.needs_settle_poll()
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

    pub fn set_hovered_link(&mut self, next: Option<HoveredOutputLink>) -> bool {
        if self.hovered_link != next {
            self.hovered_link = next;
            true
        } else {
            false
        }
    }

    pub fn set_link_modifier_held(&mut self, held: bool) -> bool {
        if self.link_modifier_held != held {
            self.link_modifier_held = held;
            true
        } else {
            false
        }
    }

    /// Apply a mouse selection update from [`BlockSelectableOutput`].
    /// Returns `true` if a plain click ended with an empty selection (so the
    /// caller can return keyboard focus to the composer input).
    pub fn apply_output_selection(&mut self, ev: BlockOutputSelEvent) -> bool {
        match ev {
            BlockOutputSelEvent::Begin {
                block_id,
                line_range,
                anchor,
                head,
                dragging,
                text,
            } => {
                self.engine.selected_block = Some(block_id);
                self.output_selection = Some(BlockOutputSelection {
                    block_id,
                    line_range,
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

    /// Update the target top clearance when switching between single-tab,
    /// multi-pane split layouts, or active search overlay.
    pub fn set_top_clearance(&mut self, multi_pane: bool, search_visible: bool, animate: bool) {
        let target = if search_visible {
            BLOCKS_TOP_PAD_SEARCH
        } else if multi_pane {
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

    pub fn set_multi_pane_clearance(&mut self, multi_pane: bool, animate: bool) {
        self.set_top_clearance(multi_pane, false, animate);
    }

    /// Scroll the Blocks feed so `block_id` is brought cleanly into view
    /// (works even when the block is currently virtualized off-screen).
    /// True if `block_id`'s rendered card currently intersects the visible
    /// scroll viewport (even if its top edge has scrolled above the viewport).
    pub fn is_block_visible_in_viewport(&self, block_id: u64) -> bool {
        let Some(&top_y) = self.last_block_offsets.get(&block_id) else {
            return false;
        };
        let vh = f32::from(self.scroll_handle.bounds().size.height);
        if vh <= 1.0 {
            return false;
        }
        let scroll_top = (-f32::from(self.scroll_handle.offset().y)).max(0.0);
        let h = self
            .block_heights
            .borrow()
            .get(&block_id)
            .map(|m| m.height)
            .unwrap_or(self.last_header_h + 64.0);
        let bottom_y = top_y + h;
        bottom_y > scroll_top + 24.0 && top_y < scroll_top + vh - 24.0
    }

    pub fn scroll_to_block(&self, block_id: u64) {
        self.scroll_to_block_line(block_id, None);
    }

    /// Scroll the Blocks feed to a specific display line inside `block_id`
    /// (used when stepping through per-block Ctrl+F matches inside very tall
    /// virtualized command blocks).
    pub fn scroll_to_block_line(&self, block_id: u64, display_line_idx: Option<usize>) {
        let Some(&block_y) = self.last_block_offsets.get(&block_id) else {
            return;
        };
        let target = if let Some(line_idx) = display_line_idx {
            let line_y = self
                .line_layout_cache
                .get(&block_id)
                .and_then(|layout| layout.y_offsets.get(line_idx).copied())
                .unwrap_or_else(|| line_idx as f32 * self.last_line_h.max(14.0));
            let viewport_h = f32::from(self.scroll_handle.bounds().size.height);
            let lead = if viewport_h > 80.0 {
                (viewport_h * 0.32).max(56.0)
            } else {
                56.0
            };
            (block_y + self.last_header_h + 38.0 + line_y - lead).max(0.0)
        } else {
            (block_y - 16.0).max(0.0)
        };
        self.scroll_handle.set_offset(point(px(0.0), px(-target)));
    }

    /// Reset the completion popup scroll position to the top (called whenever
    /// the candidate list is recomputed for a new query).
    pub fn reset_comp_scroll(&self) {
        self.comp_scroll_handle.set_offset(point(px(0.0), px(0.0)));
    }

    /// Ensure the currently selected completion row stays inside the popup's
    /// visible viewport when navigating with `↑` / `↓`.
    pub fn ensure_comp_selected_visible(&self) {
        const ROW_H: f32 = 26.0;
        const ROW_STRIDE: f32 = 28.0;
        const PAD_Y: f32 = 4.0;
        let row_top = PAD_Y + self.completion.selected as f32 * ROW_STRIDE;
        let row_bottom = row_top + ROW_H;
        let cur_top = (-f32::from(self.comp_scroll_handle.offset().y)).max(0.0);
        let raw_view_h = f32::from(self.comp_scroll_handle.bounds().size.height);
        let view_h = if raw_view_h > 1.0 { raw_view_h } else { 228.0 };
        if row_top < cur_top + PAD_Y {
            let next_y = (row_top - PAD_Y).max(0.0);
            self.comp_scroll_handle
                .set_offset(point(px(0.0), px(-next_y)));
        } else if row_bottom > cur_top + view_h - PAD_Y {
            let next_y = (row_bottom - view_h + PAD_Y).max(0.0);
            self.comp_scroll_handle
                .set_offset(point(px(0.0), px(-next_y)));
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
            self.agent_blocks.retain(|id, _| live_ids.contains(id));
            self.output_render_cache
                .retain(|id, _| live_ids.contains(id));
            self.line_layout_cache
                .retain(|id, _| live_ids.contains(id));
            self.block_heights
                .borrow_mut()
                .retain(|id, _| live_ids.contains(id));
        }
        out
    }

    /// Enter Agent Mode in the bottom composer (ready to pick model, select
    /// context blocks, and send initial + follow-up prompts into one Agent block).
    pub fn enter_agent_mode(&mut self) {
        self.agent_mode = true;
        self.completion.dismiss();
    }

    /// Close Agent Mode (only triggered when the user explicitly exits via
    /// the pinned `/agent` badge or Backspace at start of input).
    pub fn exit_agent_mode(&mut self) {
        self.agent_mode = false;
        self.active_agent_block_id = None;
        self.agent_context_block_ids.clear();
        self.context_picker_open = false;
        self.context_picker_filter = ContextBlockFilter::All;
        self.model_combo_open = false;
    }

    /// True if `block_id` matches `filter` and is eligible to be attached as
    /// context (excludes the currently active Agent block itself since its own
    /// transcript is already in memory).
    pub fn block_matches_context_filter(&self, block_id: u64, filter: ContextBlockFilter) -> bool {
        if self.agent_mode && self.active_agent_block_id == Some(block_id) {
            return false;
        }
        let is_agent = self.agent_blocks.contains_key(&block_id);
        match filter {
            ContextBlockFilter::All => true,
            ContextBlockFilter::Shell => !is_agent,
            ContextBlockFilter::Agent => is_agent,
        }
    }

    /// Toggle whether `block_id` is attached as explicit context for the next
    /// Agent prompt.
    pub fn toggle_context_block(&mut self, block_id: u64) {
        if self.agent_mode && self.active_agent_block_id == Some(block_id) {
            return;
        }
        if let Some(pos) = self
            .agent_context_block_ids
            .iter()
            .position(|&id| id == block_id)
        {
            self.agent_context_block_ids.remove(pos);
        } else if self.engine.blocks.iter().any(|b| b.id == block_id) {
            self.agent_context_block_ids.push(block_id);
        }
    }

    /// True when every eligible block matching `filter` is currently attached
    /// as Agent context (and there is at least one such block).
    pub fn are_all_context_blocks_selected(&self, filter: ContextBlockFilter) -> bool {
        let mut any = false;
        for b in &self.engine.blocks {
            if self.block_matches_context_filter(b.id, filter) {
                any = true;
                if !self.agent_context_block_ids.contains(&b.id) {
                    return false;
                }
            }
        }
        any
    }

    /// Toggle Select All / Deselect All for all eligible blocks matching
    /// `filter`: if all are already selected, deselects them all; otherwise
    /// selects them all.
    pub fn toggle_select_all_context_blocks(&mut self, filter: ContextBlockFilter) {
        if self.are_all_context_blocks_selected(filter) {
            self.clear_context_blocks_by_filter(filter);
        } else {
            self.select_context_blocks_by_filter(filter);
        }
    }

    /// Select all eligible blocks matching `filter` into Agent context (adding
    /// any not yet selected while preserving existing order).
    pub fn select_context_blocks_by_filter(&mut self, filter: ContextBlockFilter) {
        for b in &self.engine.blocks {
            if self.block_matches_context_filter(b.id, filter)
                && !self.agent_context_block_ids.contains(&b.id)
            {
                self.agent_context_block_ids.push(b.id);
            }
        }
    }

    /// Clear attached blocks matching `filter` (or all when `All`).
    pub fn clear_context_blocks_by_filter(&mut self, filter: ContextBlockFilter) {
        if filter == ContextBlockFilter::All {
            self.agent_context_block_ids.clear();
            return;
        }
        let remove_ids: HashSet<u64> = self
            .engine
            .blocks
            .iter()
            .filter(|b| self.block_matches_context_filter(b.id, filter))
            .map(|b| b.id)
            .collect();
        self.agent_context_block_ids
            .retain(|id| !remove_ids.contains(id));
    }

    /// Prune UI caches & evicted inline Agent blocks after pushing synthetic blocks.
    pub fn prune_evicted_blocks(&mut self, cx: &mut App) {
        let live_ids: HashSet<u64> = self.engine.blocks.iter().map(|b| b.id).collect();
        let evicted: Vec<Entity<super::block_agent::BlockAgentView>> = self
            .agent_blocks
            .iter()
            .filter(|(id, _)| !live_ids.contains(id))
            .map(|(_, ent)| ent.clone())
            .collect();
        for ent in evicted {
            ent.update(cx, |v, cx| v.stop_all(cx));
        }
        self.agent_blocks.retain(|id, _| live_ids.contains(id));
        self.agent_context_block_ids
            .retain(|id| live_ids.contains(id));
        if self
            .active_agent_block_id
            .is_some_and(|id| !live_ids.contains(&id))
        {
            self.active_agent_block_id = None;
        }
        self.block_select_anims.retain(|id, _| live_ids.contains(id));
        self.output_render_cache.retain(|id, _| live_ids.contains(id));
        self.line_layout_cache.retain(|id, _| live_ids.contains(id));
        self.block_heights
            .borrow_mut()
            .retain(|id, _| live_ids.contains(id));
    }

    pub fn clear_blocks(&mut self, cx: &mut App) {
        let agents: Vec<Entity<super::block_agent::BlockAgentView>> =
            self.agent_blocks.drain().map(|(_, ent)| ent).collect();
        for ent in agents {
            ent.update(cx, |v, cx| v.stop_all(cx));
        }
        self.active_agent_block_id = None;
        self.agent_context_block_ids.clear();
        self.context_picker_open = false;
        self.output_selection = None;
        self.hovered_link = None;
        self.block_select_anims.clear();
        self.output_render_cache.clear();
        self.line_layout_cache.clear();
        self.block_heights.borrow_mut().clear();
        self.last_block_offsets.clear();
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
        if self
            .hovered_link
            .as_ref()
            .is_some_and(|h| h.block_id == block_id)
        {
            self.hovered_link = None;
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
            self.engine.bump_snapshot_rev();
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
    /// Preserves sticky auto-scroll: if the user scrolled up to read earlier
    /// output, new lines do NOT yank the viewport back down.
    pub fn sync_from_session(
        &mut self,
        session: &Arc<TerminalSession>,
        prefs: BlockEnginePrefs,
    ) -> bool {
        let was_pending = self.engine.pending_scroll_bottom;
        let was_at_bottom = is_scroll_handle_at_bottom(&self.scroll_handle);
        let pal = palette();
        let default_bg = term_bg();
        let still_running = self
            .engine
            .sync_from_session(session, default_bg, prefs, |c| ansi_color_to_rgb(c, pal));
        if !was_pending && !was_at_bottom {
            self.engine.pending_scroll_bottom = false;
        }
        still_running
    }

    /// Consume and execute any pending auto-scroll-to-bottom both immediately
    /// and right after the current frame's layout pass finishes so newly added
    /// output lines never lag one frame below the fold.
    pub fn flush_scroll_bottom(&mut self, window: &mut Window, cx: &mut App) {
        if self.engine.pending_scroll_bottom {
            self.engine.pending_scroll_bottom = false;
            self.scroll_handle.scroll_to_bottom();
            let scroll = self.scroll_handle.clone();
            window.defer(cx, move |_w, _cx| {
                scroll.scroll_to_bottom();
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Blocks Mode UI rendering
// ---------------------------------------------------------------------------

pub struct BlocksRenderCallbacks {
    pub on_copy_command: Rc<dyn Fn(String, &mut App)>,
    pub on_copy_output: Rc<dyn Fn(u64, &mut App)>,
    pub on_rerun: Rc<dyn Fn(String, &mut App)>,
    pub on_toggle_collapse: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_select_block: Rc<dyn Fn(u64, &mut App)>,
    pub on_output_selection: Rc<dyn Fn(BlockOutputSelEvent, &mut Window, &mut App)>,
    pub on_hover_link: Rc<dyn Fn(u64, Option<HoveredOutputLink>, Point<Pixels>, bool, &mut App)>,
    pub on_open_link: Rc<dyn Fn(OutputLinkTarget, &mut App)>,
    pub on_link_modifier_changed: Rc<dyn Fn(bool, &mut App)>,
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
    pub on_open_search: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_agent_mode: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_toggle_context_picker: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_set_context_filter: Rc<dyn Fn(ContextBlockFilter, &mut App)>,
    pub on_toggle_context_block: Rc<dyn Fn(u64, &mut Window, &mut App)>,
    pub on_select_all_context_blocks: Rc<dyn Fn(ContextBlockFilter, &mut App)>,
    pub on_clear_context_blocks: Rc<dyn Fn(ContextBlockFilter, &mut App)>,
    pub on_toggle_model_combo: Rc<dyn Fn(&mut Window, &mut App)>,
    pub on_select_model: Rc<dyn Fn(String, String, &mut Window, &mut App)>,
    pub on_stop_agent: Rc<dyn Fn(&mut App)>,
    pub on_add_agent_files: Rc<dyn Fn(Vec<std::path::PathBuf>, &mut Window, &mut App)>,
    pub on_remove_agent_file: Rc<dyn Fn(std::path::PathBuf, &mut App)>,
    pub on_pick_agent_files: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// Ensure the bottom composer's model picker search input is initialized.
pub fn ensure_blocks_model_search(
    blocks: &mut BlocksState,
    window: &mut Window,
    cx: &mut Context<super::TerminalView>,
) {
    if blocks.model_combo_search.is_some() {
        return;
    }
    blocks.model_combo_search = Some(cx.new(|cx| {
        InputState::new(window, cx).placeholder(t!("ai_panel.search_models").to_string())
    }));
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
        InputEvent::Focus => {
            this.notify_pane_focused(cx);
            cx.notify();
        }
        InputEvent::Blur => {
            this.blocks.completion.dismiss();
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
    is_local: bool,
    completion_enabled: bool,
    search: BlocksSearchState<'_>,
    mut search_bar: Option<AnyElement>,
    transition_p: f32,
    top_pad: Pixels,
    cwd_label: &str,
    host_label: &str,
    os_id: Option<&str>,
    font_size: Pixels,
    tooltip: Option<Entity<TooltipController>>,
    callbacks: BlocksRenderCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mono_family = font_family();
    let has_running = blocks.has_running_block();
    let block_count = blocks.engine.blocks.len();
    let link_mod_held = is_link_modifier(&window.modifiers());
    blocks.link_modifier_held = link_mod_held;
    if blocks.placeholder_is_agent != blocks.agent_mode {
        blocks.placeholder_is_agent = blocks.agent_mode;
        let next_placeholder = if blocks.agent_mode {
            t!("terminal.blocks_agent_followup_placeholder").to_string()
        } else {
            t!("terminal.blocks_placeholder").to_string()
        };
        input_state.update(cx, |state, cx| {
            state.set_placeholder(next_placeholder, window, cx);
        });
    }
    let canvas_bg_rgb = rgb(term_bg());
    let list_px_f: f32 = if multi_pane { 8.0 } else { 12.0 };
    let list_px = px(list_px_f);
    let list_gap_px: f32 = if multi_pane { 8.0 } else { 10.0 };
    let list_gap = px(list_gap_px);

    let animate_borders = transition_p >= 0.999;

    // Blocks search is scoped strictly inside `search.target_block_id`, so all
    // blocks in the feed remain visible while only the target block highlights
    // and/or filters its own output lines.
    let displayed_indices: Vec<usize> = (0..blocks.engine.blocks.len()).collect();
    let mut sticky_search_overlay: Option<AnyElement> = None;

    let blocks_body: AnyElement = if blocks.engine.blocks.is_empty() {
        blocks.last_block_offsets.clear();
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
        // Compute per-block heights (using measured heights where available)
        // and cumulative Y offsets so we only construct, shape, and paint
        // blocks overlapping the visible viewport + overscan margin.
        let header_h: f32 = if multi_pane { 30.0 } else { 32.0 };
        let line_h: f32 = f32::from(font_size) * 1.38;
        blocks.last_header_h = header_h;
        blocks.last_line_h = line_h;
        let measured_feed_w = *blocks.feed_content_width.borrow();
        let card_pad_px = if multi_pane { 20.0 } else { 24.0 };
        let avail_text_w = (measured_feed_w - card_pad_px - 6.0).max(240.0);
        let approx_char_w = (f32::from(font_size) * 0.6).max(6.0);
        let wrap_cols = ((avail_text_w / approx_char_w).floor() as usize).max(24);
        let measured_map = blocks.block_heights.borrow();
        let mut slot_ranges: Vec<(f32, f32)> = Vec::with_capacity(displayed_indices.len());
        let mut cursor_y: f32 = f32::from(top_pad);
        blocks.last_block_offsets.clear();

        for (pos, &b_idx) in displayed_indices.iter().enumerate() {
            let b = &blocks.engine.blocks[b_idx];
            let is_search_target = search.target_block_id == Some(b.id);
            let block_search_open = is_search_target && search_bar.is_some();
            let block_filter_active =
                is_search_target && search.filter_only && !search.query.is_empty();
            let effective_collapsed = b.collapsed && !block_search_open;
            let card_h = measured_map
                .get(&b.id)
                .filter(|m| {
                    (blocks.agent_blocks.contains_key(&b.id) || m.output_rev == b.output_rev)
                        && m.collapsed == effective_collapsed
                        && m.filter_active == block_filter_active
                        && m.search_open == block_search_open
                })
                .map(|m| m.height)
                .unwrap_or_else(|| {
                    if effective_collapsed {
                        header_h + COLLAPSED_SUMMARY_H
                    } else if blocks.agent_blocks.contains_key(&b.id) {
                        header_h + 180.0
                    } else if block_filter_active {
                        let matched = b
                            .lines
                            .iter()
                            .filter(|l| line_matches_query(l, search.query))
                            .count();
                        let body_h = (matched.max(1) as f32 * line_h + 44.0).max(MIN_SEARCH_OUTPUT_H);
                        header_h + body_h
                    } else {
                        let cached_total_h = blocks
                            .line_layout_cache
                            .get(&b.id)
                            .filter(|l| l.output_rev == b.output_rev && l.filter_key.is_empty())
                            .and_then(|l| l.y_offsets.last().copied());
                        let vis_lines = b.lines.len();
                        let min_body = if block_search_open {
                            MIN_SEARCH_OUTPUT_H
                        } else {
                            MIN_EXPANDED_OUTPUT_H
                        };
                        let extra = if block_search_open { 42.0 } else { 18.0 };
                        let body_h = if let Some(h) = cached_total_h {
                            (h + extra).max(min_body)
                        } else if vis_lines == 0 {
                            min_body
                        } else {
                            (vis_lines as f32 * line_h + extra).max(min_body)
                        };
                        header_h + body_h
                    }
                });
            let is_last = pos + 1 == displayed_indices.len();
            let slot_h = card_h + if is_last { 0.0 } else { list_gap_px };
            blocks.last_block_offsets.insert(b.id, cursor_y);
            slot_ranges.push((cursor_y, cursor_y + slot_h));
            cursor_y += slot_h;
        }
        drop(measured_map);

        let viewport_h = f32::from(blocks.scroll_handle.bounds().size.height);
        let scroll_top = (-f32::from(blocks.scroll_handle.offset().y)).max(0.0);
        let total_disp = displayed_indices.len();

        let (mut first_vis, mut last_vis) = if viewport_h > 1.0 && total_disp > 8 {
            let win_top = (scroll_top - VIRTUAL_OVERSCAN_PX).max(0.0);
            let win_bottom = scroll_top + viewport_h + VIRTUAL_OVERSCAN_PX;
            let first = slot_ranges
                .iter()
                .position(|&(_, end)| end >= win_top)
                .unwrap_or(total_disp.saturating_sub(1));
            let last = slot_ranges
                .iter()
                .rposition(|&(start, _)| start <= win_bottom)
                .unwrap_or(first)
                .max(first);
            (first, last)
        } else {
            (0, total_disp - 1)
        };
        // Keep the searched block mounted while its inline search input is open
        // so typing or Esc never loses the focused InputState during scroll.
        if search_bar.is_some()
            && let Some(target_id) = search.target_block_id
            && let Some(target_pos) = displayed_indices
                .iter()
                .position(|&idx| blocks.engine.blocks[idx].id == target_id)
        {
            first_vis = first_vis.min(target_pos);
            last_vis = last_vis.max(target_pos);
        }

        let top_spacer_h = if first_vis > 0 {
            (slot_ranges[first_vis].0 - f32::from(top_pad)).max(0.0)
        } else {
            0.0
        };
        let bottom_spacer_h = if last_vis + 1 < total_disp {
            (cursor_y - slot_ranges[last_vis].1).max(0.0)
        } else {
            0.0
        };

        // Reserve top clearance (12px single-tab ↔ 34px multi-pane ↔ 42px search)
        // so the first block's header never sits underneath floating chrome.
        let mut list = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .px(list_px)
            .pb_2p5()
            .pt(top_pad);

        if top_spacer_h > 0.5 {
            list = list.child(div().w_full().h(px(top_spacer_h)).flex_shrink_0());
        }

        let selected_id = blocks.engine.selected_block;
        let visible_slice = &displayed_indices[first_vis..=last_vis];
        let block_select_ps: Vec<f32> = visible_slice
            .iter()
            .map(|&b_idx| {
                let id = blocks.engine.blocks[b_idx].id;
                (id, pane_active && selected_id == Some(id))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(id, sel)| blocks.sample_block_select(id, sel, animate_borders, window))
            .collect();

        let local_home = is_local.then(dirs::home_dir).flatten();
        let output_sel_ref = blocks.output_selection.as_ref();
        let hovered_link_ref = blocks.hovered_link.as_ref();
        let agent_blocks_ref = &blocks.agent_blocks;
        let active_agent_block_id = if blocks.agent_mode {
            blocks.active_agent_block_id
        } else {
            None
        };
        let attached_context_ids: HashSet<u64> =
            blocks.agent_context_block_ids.iter().copied().collect();
        let render_cache = &mut blocks.output_render_cache;
        let line_layout_cache = &mut blocks.line_layout_cache;
        let block_heights_rc = blocks.block_heights.clone();
        let feed_width_rc = blocks.feed_content_width.clone();

        // Mount the per-block Ctrl+F search bar as a sticky overlay on
        // `blocks_wrap`. Keeping it mounted while `visible == false` lets
        // `render_search_bar`'s built-in close easing (`h(28 -> 0)` +
        // `opacity(1 -> 0)`) play smoothly in place without occluding clicks.
        let search_bar_visible = search.target_block_id.is_some();
        if let Some(bar) = search_bar.take() {
            let pinned_y = if let Some(target_id) = search.target_block_id
                && let Some(target_pos) = displayed_indices
                    .iter()
                    .position(|&idx| blocks.engine.blocks[idx].id == target_id)
            {
                let (b_top, slot_end) = slot_ranges[target_pos];
                let is_last_target = target_pos + 1 == total_disp;
                let b_bottom = slot_end - if is_last_target { 0.0 } else { list_gap_px };
                let y = compute_sticky_search_top(
                    b_top,
                    b_bottom,
                    header_h,
                    scroll_top,
                    viewport_h,
                    multi_pane,
                );
                blocks.last_search_pinned_y = y;
                y
            } else {
                blocks.last_search_pinned_y
            };
            sticky_search_overlay = Some(
                div()
                    .absolute()
                    .top(px(pinned_y))
                    .right(px(list_px_f + 8.0))
                    .flex()
                    .flex_col()
                    .items_end()
                    .when(search_bar_visible, |el| el.occlude())
                    .child(bar)
                    .into_any_element(),
            );
        }

        let has_active_search_bar = search_bar_visible && sticky_search_overlay.is_some();

        for ((offset_pos, &b_idx), select_p) in
            visible_slice.iter().enumerate().zip(block_select_ps)
        {
            let block = &blocks.engine.blocks[b_idx];
            let block_id = block.id;
            let block_rev = block.output_rev;
            let block_top_y = slot_ranges[first_vis + offset_pos].0;
            let is_search_target = search.target_block_id == Some(block_id);
            let block_search_open = is_search_target && has_active_search_bar;
            let block_filter_active =
                is_search_target && search.filter_only && !search.query.is_empty();
            let effective_collapsed = block.collapsed && !block_search_open;
            let is_last = first_vis + offset_pos + 1 == total_disp;
            let block_sel = output_sel_ref.filter(|s| s.block_id == block_id);
            let block_hovered_link = hovered_link_ref.filter(|h| h.block_id == block_id);
            let agent_view = agent_blocks_ref.get(&block_id).cloned();
            let is_active_agent_block = active_agent_block_id == Some(block_id);
            let is_attached_context = attached_context_ids.contains(&block_id);
            let heights_for_canvas = block_heights_rc.clone();
            let width_for_canvas = feed_width_rc.clone();

            let card = render_command_block(
                pane_id,
                block,
                agent_view,
                is_active_agent_block,
                is_attached_context,
                select_p,
                multi_pane,
                pane_active,
                is_local,
                cwd_label,
                local_home.as_deref(),
                block_sel,
                block_hovered_link,
                link_mod_held,
                search,
                block_search_open,
                block_top_y,
                header_h,
                scroll_top,
                viewport_h,
                wrap_cols,
                render_cache,
                line_layout_cache,
                &mono_family,
                font_size,
                tooltip.clone(),
                &callbacks,
                window,
                cx,
            );

            // Measure exact rendered card height & width in prepaint (zero
            // paint cost) so block-level spacers and wrapped-line height
            // estimates stay synchronized with real layout dimensions.
            let measure_probe = canvas(
                move |bounds, _window, _cx| {
                    let h = f32::from(bounds.size.height);
                    let w = f32::from(bounds.size.width);
                    if w > 1.0 {
                        *width_for_canvas.borrow_mut() = w;
                    }
                    if h > 1.0 {
                        heights_for_canvas.borrow_mut().insert(
                            block_id,
                            MeasuredBlockHeight {
                                output_rev: block_rev,
                                collapsed: effective_collapsed,
                                filter_active: block_filter_active,
                                search_open: block_search_open,
                                height: h,
                            },
                        );
                    }
                },
                |_bounds, _state, _window, _cx| {},
            )
            .absolute()
            .inset_0();

            list = list.child(
                div()
                    .relative()
                    .w_full()
                    .min_w_0()
                    .when(!is_last, |el| el.mb(list_gap))
                    .child(card)
                    .child(measure_probe),
            );
        }

        if bottom_spacer_h > 0.5 {
            list = list.child(div().w_full().h(px(bottom_spacer_h)).flex_shrink_0());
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
        if blocks.last_popup_rev != blocks.completion.items_rev {
            blocks.last_popup_items = blocks.completion.items.clone();
            blocks.last_popup_rev = blocks.completion.items_rev;
        }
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
    const COMP_ROW_GAP: f32 = 2.0;
    const COMP_ROW_STRIDE: f32 = COMP_ROW_H + COMP_ROW_GAP;
    const COMP_PAD_Y: f32 = 4.0;
    const COMP_MAX_MENU_H: f32 = 8.0 * COMP_ROW_H + 7.0 * COMP_ROW_GAP + COMP_PAD_Y * 2.0 + 2.0;
    const COMP_OVERSCAN_ROWS: usize = 4;

    let display_count = if comp_visible {
        blocks.completion.items.len()
    } else {
        blocks.last_popup_items.len()
    };
    let natural_menu_h = if display_count > 0 {
        let n = display_count as f32;
        (n * COMP_ROW_H + (n - 1.0).max(0.0) * COMP_ROW_GAP + COMP_PAD_Y * 2.0 + 2.0)
            .min(COMP_MAX_MENU_H)
    } else {
        0.0
    };
    let cur_menu_h = blocks.sample_comp_menu_height(comp_visible, natural_menu_h, window);
    let show_comp_popup = comp_presence.is_mounted() && display_count > 0;
    if !show_comp_popup && !comp_visible && !blocks.last_popup_items.is_empty() {
        blocks.last_popup_items.clear();
        blocks.last_popup_rev = u64::MAX;
    }
    let display_items = if comp_visible {
        &blocks.completion.items
    } else {
        &blocks.last_popup_items
    };

    let comp_popup: Option<AnyElement> = if show_comp_popup {
        let opacity = comp_presence.progress.clamp(0.0, 1.0);
        let total_items = display_items.len();
        let scroll_top = (-f32::from(blocks.comp_scroll_handle.offset().y)).max(0.0);
        let first_vis = (((scroll_top - COMP_PAD_Y) / COMP_ROW_STRIDE).floor().max(0.0) as usize)
            .saturating_sub(COMP_OVERSCAN_ROWS)
            .min(total_items.saturating_sub(1));
        let vis_span =
            ((cur_menu_h / COMP_ROW_STRIDE).ceil() as usize) + COMP_OVERSCAN_ROWS * 2 + 2;
        let last_vis = (first_vis + vis_span).min(total_items - 1);
        let top_spacer_h = first_vis as f32 * COMP_ROW_STRIDE;
        let bottom_spacer_h = (total_items - 1 - last_vis) as f32 * COMP_ROW_STRIDE;

        let mut popup_rows = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .px_1()
            .py(px(COMP_PAD_Y));

        if top_spacer_h > 0.5 {
            popup_rows = popup_rows.child(div().w_full().h(px(top_spacer_h)).flex_shrink_0());
        }

        let raw_sel = if comp_visible {
            blocks.completion.selected
        } else {
            blocks.last_popup_selected
        };
        let selected_idx = raw_sel.min(total_items.saturating_sub(1));
        for idx in first_vis..=last_vis {
            let item = &display_items[idx];
            let is_sel = idx == selected_idx;
            let is_last_row = idx + 1 == total_items;
            let on_pick = callbacks.on_pick_completion.clone();
            let (icon_path, icon_color) = match item.kind {
                // Keep every completion icon & accent strictly in sync with the
                // corresponding panel / sidebar icons (`HistoryCommandPanel`,
                // `SnippetsPanel`, `AiPanel`, `SftpPanel`, `Sidebar`).
                CompletionKind::History => ("icons/clock.svg", term_yellow()),
                CompletionKind::Snippet => ("icons/braces.svg", term_cyan()),
                CompletionKind::Slash => ("icons/sparkles.svg", term_magenta()),
                CompletionKind::Command => ("icons/square-terminal.svg", term_green()),
                CompletionKind::Subcommand => ("icons/chevron-right.svg", input_border_focused()),
                CompletionKind::Directory => ("icons/folder.svg", term_blue()),
                CompletionKind::File => ("icons/file.svg", text_muted()),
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
                    .flex_shrink_0()
                    .when(!is_last_row, |el| el.mb(px(COMP_ROW_GAP)))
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
                                    .size(px(18.0))
                                    .rounded(RADIUS_SM)
                                    .bg(rgba((icon_color << 8) | 0x20))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .flex_shrink_0()
                                    .child(
                                        svg()
                                            .path(icon_path)
                                            .size(px(11.5))
                                            .text_color(rgb(icon_color)),
                                    ),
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

        if bottom_spacer_h > 0.5 {
            popup_rows = popup_rows.child(div().w_full().h(px(bottom_spacer_h)).flex_shrink_0());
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
                .child(
                    ScrollView::new(ElementId::Name(
                        format!("blocks-comp-scroll-{pane_id}").into(),
                    ))
                    .handle(blocks.comp_scroll_handle.clone())
                    .size_full()
                    .child(popup_rows),
                )
                .into_any_element(),
        )
    } else {
        None
    };

    // Pinned bottom Blocks-style composer panel
    let draft_text = input_state.read(cx).value().to_string();
    let draft_starts_agent = strip_agent_trigger(&draft_text).is_some();
    let agent_mode = blocks.agent_mode;
    let show_agent_controls = agent_mode
        || draft_starts_agent
        || blocks.context_picker_open
        || !blocks.agent_context_block_ids.is_empty();
    let active_agent_busy = agent_mode
        && blocks
            .active_agent_block_id
            .and_then(|id| blocks.agent_blocks.get(&id))
            .is_some_and(|ent| ent.read(cx).is_streaming_or_compacting());

    let on_interrupt = callbacks.on_interrupt.clone();
    let on_stop_agent = callbacks.on_stop_agent.clone();
    let on_clear = callbacks.on_clear.clone();
    let on_submit = callbacks.on_submit.clone();
    let on_history_nav = callbacks.on_history_nav.clone();
    let on_history_nav_down = callbacks.on_history_nav.clone();
    let on_accept_completion = callbacks.on_accept_completion.clone();
    let on_accept_completion_right = callbacks.on_accept_completion.clone();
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
    let on_open_search_action = callbacks.on_open_search.clone();
    let on_open_search_key = callbacks.on_open_search.clone();
    let on_toggle_agent_mode = callbacks.on_toggle_agent_mode.clone();
    let on_toggle_context_picker = callbacks.on_toggle_context_picker.clone();
    let on_toggle_context_picker_close = callbacks.on_toggle_context_picker.clone();
    let on_set_context_filter = callbacks.on_set_context_filter.clone();
    let on_toggle_context_block_list = callbacks.on_toggle_context_block.clone();
    let on_toggle_context_block_chip = callbacks.on_toggle_context_block.clone();
    let on_select_all_ctx = callbacks.on_select_all_context_blocks.clone();
    let on_clear_ctx = callbacks.on_clear_context_blocks.clone();
    let on_toggle_model_combo = callbacks.on_toggle_model_combo.clone();
    let on_select_model = callbacks.on_select_model.clone();
    let on_add_agent_files = callbacks.on_add_agent_files.clone();
    let on_remove_agent_file = callbacks.on_remove_agent_file.clone();
    let on_pick_agent_files = callbacks.on_pick_agent_files.clone();
    let input_for_right = input_state.clone();
    let input_for_keys = input_state.clone();
    let comp_open_for_keys = !agent_mode
        && completion_enabled
        && blocks.completion.open
        && !blocks.completion.items.is_empty();
    let comp_user_navigated = comp_open_for_keys && blocks.completion.user_navigated;
    let has_comp_candidates =
        !agent_mode && completion_enabled && !blocks.completion.items.is_empty();
    let has_output_sel = blocks.has_output_selection();
    let is_multiline_draft = draft_text.contains('\n');
    let blocks_kb = crate::keybinds::resolve_blocks_keybinds();
    let complete_is_plain_tab = blocks_kb.complete_is_plain_tab();

    let agent_visual_active = agent_mode || draft_starts_agent;
    let focus_accent = if sync_input {
        term_yellow()
    } else if agent_visual_active {
        AGENT_PINK
    } else {
        input_border_hover()
    };
    let composer_rest_border: Hsla = if agent_visual_active && pane_active {
        rgba((AGENT_PINK << 8) | 0x7A).into()
    } else if pane_active {
        rgba((border() << 8) | 0xE6).into()
    } else {
        rgba((border() << 8) | 0x70).into()
    };
    let composer_focus_border: Hsla = if agent_visual_active {
        rgba((AGENT_PINK << 8) | 0xC8).into()
    } else {
        rgba((focus_accent << 8) | 0xE6).into()
    };
    // Pure neutral luminance elevation: Shell composer sits on recessed
    // `input_bg`, while Agent mode lifts cleanly one step onto `command_bg`.
    let composer_box_bg: Hsla = if agent_visual_active {
        if pane_active {
            rgba((command_bg() << 8) | 0xFA).into()
        } else {
            rgba((command_bg() << 8) | 0xC8).into()
        }
    } else if pane_active {
        rgba((input_bg() << 8) | 0xFA).into()
    } else {
        rgba((input_bg() << 8) | 0xC8).into()
    };
    let composer_header_bg: Hsla = if agent_visual_active {
        rgba((surface_hover() << 8) | if pane_active { 0xE6 } else { 0x99 }).into()
    } else {
        rgba((command_bg() << 8) | if pane_active { 0xE6 } else { 0x99 }).into()
    };
    let composer_header_border: Hsla = rgba((border() << 8) | 0x99).into();
    let composer_agent_bar_bg: Hsla = rgba((command_bg() << 8) | 0xCC).into();
    let composer_id = ElementId::Name(format!("blocks-composer-box-{pane_id}").into());
    let composer_pad_x = if multi_pane { px(8.0) } else { px(12.0) };
    let composer_pad_b = if multi_pane { px(8.0) } else { px(10.0) };
    let composer_inner_px = if multi_pane { px(10.0) } else { px(12.0) };
    let composer_focused_visual = pane_active && input_focused;
    let composer_focus_p =
        blocks.sample_composer_focus(composer_focused_visual, animate_borders, window);
    let composer_border_color =
        lerp_hsla(composer_rest_border, composer_focus_border, composer_focus_p);

    // Searchable provider·model dropdown rendered inside the bottom input area
    // whenever Agent mode is active (or while typing `/agent`).
    let model_combo_el: Option<AnyElement> = if show_agent_controls {
        let ai_cfg = crabport_core::config::snapshot().ai;
        let active_id = ai_cfg
            .active_provider()
            .map(|p| p.id.clone())
            .unwrap_or_default();
        let mut items: Vec<(String, String)> = Vec::new();
        let mut labels: Vec<(String, Option<&'static str>)> = Vec::new();
        for entry in &ai_cfg.providers {
            let prefix = picker_prefix(entry);
            let mut pushed = false;
            if let Some(models) = blocks.models_by_provider.get(&entry.id) {
                for model in models {
                    let icon = crate::icons::ai_model_icon(
                        model,
                        &entry.name,
                        &entry.provider_type,
                        &entry.base_url,
                    );
                    labels.push((format!("{prefix}: {model}"), icon));
                    items.push((entry.id.clone(), model.clone()));
                    pushed = true;
                }
            }
            if !pushed && entry.id == active_id && !ai_cfg.model.trim().is_empty() {
                let icon = crate::icons::ai_model_icon(
                    &ai_cfg.model,
                    &entry.name,
                    &entry.provider_type,
                    &entry.base_url,
                );
                labels.push((format!("{prefix}: {}", ai_cfg.model), icon));
                items.push((entry.id.clone(), ai_cfg.model.clone()));
            }
        }
        let selected_idx = items
            .iter()
            .position(|(pid, m)| pid == &active_id && m == &ai_cfg.model);
        let mut combo = Dropdown::new(ElementId::Name(
            format!("blocks-agent-model-combo-{pane_id}").into(),
        ))
        .is_open(blocks.model_combo_open)
        .open_upward()
        .compact()
        .placeholder(if blocks.model_fetching_count > 0 {
            t!("ai_panel.fetching").to_string()
        } else {
            t!("ai_panel.model").to_string()
        });
        if let Some(idx) = selected_idx {
            combo = combo.selected(idx);
        }
        if let Some(search_in) = blocks.model_combo_search.clone() {
            combo = combo.searchable(search_in);
        }
        for (label, icon) in &labels {
            combo = combo.item_with_color_icon(label.clone(), *icon);
        }
        let on_toggle_cb = on_toggle_model_combo.clone();
        let on_select_cb = on_select_model.clone();
        let search_for_clear = blocks.model_combo_search.clone();
        Some(
            combo
                .on_toggle(move |w, cx| on_toggle_cb(w, cx))
                .on_change(move |idx, w, cx| {
                    if let Some((pid, model)) = items.get(idx) {
                        on_select_cb(pid.clone(), model.clone(), w, cx);
                    }
                    if let Some(s) = &search_for_clear {
                        s.update(cx, |state, cx| state.set_value("", w, cx));
                    }
                })
                .into_any_element(),
        )
    } else {
        None
    };

    // Context-block checklist popover floating directly above the bottom input
    // with smooth Popover slide + opacity easing and an animated `Tabs` group
    // (`All` / `Native` / `Agent`) whose content height smoothly scales as
    // panes grow or shrink.
    let ctx_visible = blocks.context_picker_open && show_agent_controls;
    let ctx_presence = Presence::new(
        ElementId::Name(format!("blocks-ctx-presence-{pane_id}").into()),
        ctx_visible,
        duration_popover(),
        EASE_FLUID,
    )
    .sample(window, cx);
    let ctx_tabs_id = ElementId::Name(format!("blocks-ctx-tabs-{pane_id}").into());
    if !ctx_presence.is_mounted() && blocks.ctx_popup_was_mounted {
        blocks.ctx_popup_was_mounted = false;
        Tabs::cleanup_animation(&ctx_tabs_id, 3);
    }

    let ctx_filter = blocks.context_picker_filter;
    let all_eligible_blocks: Vec<(u64, bool, String, usize)> = blocks
        .engine
        .blocks
        .iter()
        .filter(|b| blocks.block_matches_context_filter(b.id, ContextBlockFilter::All))
        .map(|b| {
            if let Some(agent_ent) = blocks.agent_blocks.get(&b.id) {
                let turns = agent_ent.read(cx).user_turn_count().max(1);
                (b.id, true, b.command.clone(), turns)
            } else {
                (b.id, false, b.command.clone(), b.lines.len())
            }
        })
        .collect();
    let shell_eligible_blocks: Vec<(u64, bool, String, usize)> = all_eligible_blocks
        .iter()
        .filter(|(_, is_agent, _, _)| !*is_agent)
        .cloned()
        .collect();
    let agent_eligible_blocks: Vec<(u64, bool, String, usize)> = all_eligible_blocks
        .iter()
        .filter(|(_, is_agent, _, _)| *is_agent)
        .cloned()
        .collect();
    let active_filter_non_empty = match ctx_filter {
        ContextBlockFilter::All => !all_eligible_blocks.is_empty(),
        ContextBlockFilter::Shell => !shell_eligible_blocks.is_empty(),
        ContextBlockFilter::Agent => !agent_eligible_blocks.is_empty(),
    };
    let all_selected_in_filter = blocks.are_all_context_blocks_selected(ctx_filter);
    let attached_set: HashSet<u64> = blocks.agent_context_block_ids.iter().copied().collect();

    let context_popup: Option<AnyElement> = if ctx_presence.is_mounted() {
        blocks.ctx_popup_was_mounted = true;
        let opacity = ctx_presence.progress.clamp(0.0, 1.0);
        let slide_mb = px(4.0 - (1.0 - opacity) * 12.0);
        let popup_pad_x = if multi_pane { px(8.0) } else { px(12.0) };

        let build_ctx_pane = |pane_idx: usize,
                              items: &[(u64, bool, String, usize)],
                              empty_msg: String,
                              scroll_handle: ScrollHandle|
         -> (AnyElement, f32) {
            const CTX_ROW_H: f32 = 26.0;
            const CTX_ROW_GAP: f32 = 2.0;
            const CTX_ROW_STRIDE: f32 = CTX_ROW_H + CTX_ROW_GAP;
            const CTX_PAD_TOP: f32 = 4.0;
            const CTX_PAD_Y: f32 = CTX_PAD_TOP * 2.0;
            const CTX_EMPTY_H: f32 = 36.0;
            const CTX_MAX_H: f32 = 188.0;
            const CTX_OVERSCAN_ROWS: usize = 4;

            let pane_h = if items.is_empty() {
                CTX_EMPTY_H
            } else {
                let n = items.len() as f32;
                (n * CTX_ROW_H + (n - 1.0) * CTX_ROW_GAP + CTX_PAD_Y).min(CTX_MAX_H)
            };

            let mut rows = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .px_1()
                .py(px(CTX_PAD_TOP));
            if items.is_empty() {
                rows = rows.child(
                    div()
                        .w_full()
                        .h(px(CTX_EMPTY_H - CTX_PAD_Y))
                        .px_2()
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(rgb(text_muted()))
                        .child(empty_msg),
                );
            } else {
                let total_items = items.len();
                let scroll_top = (-f32::from(scroll_handle.offset().y)).max(0.0);
                let first_vis = (((scroll_top - CTX_PAD_TOP) / CTX_ROW_STRIDE)
                    .floor()
                    .max(0.0) as usize)
                    .saturating_sub(CTX_OVERSCAN_ROWS)
                    .min(total_items.saturating_sub(1));
                let vis_span =
                    ((pane_h / CTX_ROW_STRIDE).ceil() as usize) + CTX_OVERSCAN_ROWS * 2 + 2;
                let last_vis = (first_vis + vis_span).min(total_items - 1);
                let top_spacer_h = first_vis as f32 * CTX_ROW_STRIDE;
                let bottom_spacer_h = (total_items - 1 - last_vis) as f32 * CTX_ROW_STRIDE;

                if top_spacer_h > 0.5 {
                    rows = rows.child(div().w_full().h(px(top_spacer_h)).flex_shrink_0());
                }

                for idx in first_vis..=last_vis {
                    let (bid, is_agent_blk, cmd, metric_cnt) = &items[idx];
                    let bid = *bid;
                    let is_agent_blk = *is_agent_blk;
                    let is_last_row = idx + 1 == total_items;
                    let checked = attached_set.contains(&bid);
                    let toggle_cb = on_toggle_context_block_list.clone();
                    let kind_accent = if is_agent_blk {
                        AGENT_PINK
                    } else {
                        term_cyan()
                    };
                    let meta_label = if is_agent_blk {
                        t!("terminal.blocks_agent_turns_short", count = *metric_cnt).to_string()
                    } else {
                        format!("{metric_cnt}L")
                    };
                    rows = rows.child(ContextPickerRow {
                        id: ElementId::Name(
                            format!("blocks-ctx-row-{pane_id}-{pane_idx}-{bid}").into(),
                        ),
                        row_h: CTX_ROW_H,
                        bottom_gap: if is_last_row { 0.0 } else { CTX_ROW_GAP },
                        checked,
                        interactive: ctx_visible,
                        is_agent_blk,
                        kind_accent,
                        index_label: format!("#{}", idx + 1),
                        cmd: cmd.clone(),
                        meta_label,
                        mono_family: mono_family.clone(),
                        on_toggle: Rc::new(move |w, cx| toggle_cb(bid, w, cx)),
                    });
                }

                if bottom_spacer_h > 0.5 {
                    rows = rows.child(div().w_full().h(px(bottom_spacer_h)).flex_shrink_0());
                }
            }

            let pane_el = ScrollView::new(ElementId::Name(
                format!("blocks-ctx-scroll-{pane_id}-{pane_idx}").into(),
            ))
            .handle(scroll_handle)
            .size_full()
            .child(rows)
            .into_any_element();
            (pane_el, pane_h)
        };

        let (all_pane_el, all_h) = build_ctx_pane(
            0,
            &all_eligible_blocks,
            t!("terminal.blocks_agent_context_empty").to_string(),
            blocks.context_scroll_handles[0].clone(),
        );
        let (shell_pane_el, shell_h) = build_ctx_pane(
            1,
            &shell_eligible_blocks,
            t!("terminal.blocks_agent_context_empty_shell").to_string(),
            blocks.context_scroll_handles[1].clone(),
        );
        let (agent_pane_el, agent_h) = build_ctx_pane(
            2,
            &agent_eligible_blocks,
            t!("terminal.blocks_agent_context_empty_agent").to_string(),
            blocks.context_scroll_handles[2].clone(),
        );

        let active_tab_ix = match ctx_filter {
            ContextBlockFilter::All => 0,
            ContextBlockFilter::Shell => 1,
            ContextBlockFilter::Agent => 2,
        };
        let set_filter_cb = on_set_context_filter.clone();
        let ctx_tabs = Tabs::new(ctx_tabs_id)
            .active(active_tab_ix)
            .compact()
            .ctrl_height(px(22.0))
            .ctrl_width(px(276.0))
            .gap_1()
            .ctrl_style(|s| s.mx_2().mt_1p5())
            .on_change(move |idx, _w, cx| {
                let next = match idx {
                    1 => ContextBlockFilter::Shell,
                    2 => ContextBlockFilter::Agent,
                    _ => ContextBlockFilter::All,
                };
                set_filter_cb(next, cx);
            })
            .pane(
                TabPane::new(
                    format!(
                        "{} ({})",
                        t!("terminal.blocks_agent_context_filter_all"),
                        all_eligible_blocks.len()
                    ),
                    all_pane_el,
                )
                .height(px(all_h)),
            )
            .pane(
                TabPane::new(
                    format!(
                        "{} ({})",
                        t!("terminal.blocks_agent_context_filter_shell"),
                        shell_eligible_blocks.len()
                    ),
                    shell_pane_el,
                )
                .icon("icons/square-terminal.svg")
                .height(px(shell_h)),
            )
            .pane(
                TabPane::new(
                    format!(
                        "{} ({})",
                        t!("terminal.blocks_agent_context_filter_agent"),
                        agent_eligible_blocks.len()
                    ),
                    agent_pane_el,
                )
                .icon("icons/sparkles.svg")
                .height(px(agent_h)),
            );

        Some(
            div()
                .absolute()
                .left(popup_pad_x)
                .right(popup_pad_x)
                .bottom_full()
                .mb(slide_mb)
                .opacity(opacity)
                .rounded(RADIUS_LG)
                .bg(rgba((command_bg() << 8) | 0xFA))
                .border_1()
                .border_color(rgba((border() << 8) | 0xCC))
                .overflow_hidden()
                .when(ctx_visible, |el| el.occlude())
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .border_b_1()
                        .border_color(rgba((border() << 8) | 0x55))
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
                                .gap_1()
                                .child(
                                    svg()
                                        .path("icons/layers.svg")
                                        .size(px(11.5))
                                        .text_color(rgb(text_muted())),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(text_primary()))
                                        .child(
                                            t!("terminal.blocks_agent_context_title").to_string(),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(active_filter_non_empty, |el| {
                                    let all_cb = on_select_all_ctx.clone();
                                    let clr_cb = on_clear_ctx.clone();
                                    let select_all_color = match ctx_filter {
                                        ContextBlockFilter::Agent => AGENT_PINK,
                                        ContextBlockFilter::Shell => term_cyan(),
                                        ContextBlockFilter::All => input_border_focused(),
                                    };
                                    let select_all_tip = if all_selected_in_filter {
                                        t!("terminal.blocks_agent_context_deselect_all").to_string()
                                    } else {
                                        t!("terminal.blocks_agent_context_all").to_string()
                                    };
                                    el.child(
                                        block_action_icon(
                                            ElementId::Name(
                                                format!("blocks-ctx-all-{pane_id}").into(),
                                            ),
                                            "icons/circle-check.svg",
                                            select_all_color,
                                            select_all_tip,
                                            tooltip.clone(),
                                            move |_w, cx| all_cb(ctx_filter, cx),
                                        )
                                        .active(all_selected_in_filter),
                                    )
                                    .child(block_action_icon(
                                        ElementId::Name(
                                            format!("blocks-ctx-clr-{pane_id}").into(),
                                        ),
                                        "icons/trash.svg",
                                        term_red(),
                                        t!("terminal.blocks_agent_context_clear").to_string(),
                                        tooltip.clone(),
                                        move |_w, cx| clr_cb(ctx_filter, cx),
                                    ))
                                })
                                .child(
                                    div()
                                        .id(ElementId::Name(
                                            format!("blocks-ctx-close-{pane_id}").into(),
                                        ))
                                        .size(px(18.0))
                                        .rounded(RADIUS_SM)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgba((surface_hover() << 8) | 0xA0)))
                                        .on_click(move |_e, w, cx| {
                                            cx.stop_propagation();
                                            on_toggle_context_picker_close(w, cx);
                                        })
                                        .child(
                                            svg()
                                                .path("icons/x.svg")
                                                .size(px(11.0))
                                                .text_color(rgb(text_muted())),
                                        ),
                                ),
                        ),
                )
                .child(ctx_tabs)
                .into_any_element(),
        )
    } else {
        None
    };

    // Selected context pills displayed right inside the bottom input box with
    // smooth row enter/exit + per-chip inline Reveal transitions (Native
    // command blocks in cyan + terminal icon; Agent blocks in magenta +
    // sparkles icon). Deferred while `context_picker_open` is true so toggling
    // items inside the open popover never grows the composer or shifts the
    // popover under the cursor.
    let has_attached_chips = show_agent_controls
        && !blocks.context_picker_open
        && !blocks.agent_context_block_ids.is_empty();
    let chips_row_dur = if blocks.context_picker_open {
        duration_fast()
    } else {
        duration_moderate()
    };
    let chips_row_presence = Presence::new(
        ElementId::Name(format!("blocks-ctx-chips-row-presence-{pane_id}").into()),
        has_attached_chips,
        chips_row_dur,
        EASE_FLUID,
    )
    .sample(window, cx);

    // Maintain a snapshot list so individual removed chips and the closing row
    // animate out smoothly instead of snapping away.
    if !chips_row_presence.is_mounted() {
        blocks.ctx_chip_snapshots.clear();
    } else if has_attached_chips {
        for &bid in &blocks.agent_context_block_ids {
            if !blocks.ctx_chip_snapshots.iter().any(|(id, _, _)| *id == bid)
                && let Some(b) = blocks.engine.blocks.iter().find(|b| b.id == bid)
            {
                let is_agent_chip = blocks.agent_blocks.contains_key(&bid);
                blocks
                    .ctx_chip_snapshots
                    .push((bid, is_agent_chip, b.command.clone()));
            }
        }
        // Keep currently attached chips plus any recently detached chip whose
        // inline `Presence` is still animating out.
        let mut keep_ids: Vec<u64> = Vec::with_capacity(blocks.ctx_chip_snapshots.len());
        for (bid, _, _) in &blocks.ctx_chip_snapshots {
            let live = attached_set.contains(bid);
            let chip_p = Presence::new(
                ElementId::Name(format!("blocks-ctx-chip-p-{pane_id}-{bid}").into()),
                live,
                duration_fast(),
                EASE_FLUID,
            )
            .sample(window, cx);
            if live || chip_p.is_mounted() {
                keep_ids.push(*bid);
            }
        }
        blocks
            .ctx_chip_snapshots
            .retain(|(id, _, _)| keep_ids.contains(id));
    }

    let attached_chips_row: Option<AnyElement> =
        if chips_row_presence.is_mounted() && !blocks.ctx_chip_snapshots.is_empty() {
            let row_p = chips_row_presence.progress.clamp(0.0, 1.0);
            let row_settled = has_attached_chips && row_p >= 0.999;
            let mut chips = div()
                .w_full()
                .min_w_0()
                .px(composer_inner_px)
                .pt_1p5()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1();
            for (bid, is_agent_chip, cmd) in &blocks.ctx_chip_snapshots {
                let bid = *bid;
                let is_agent_chip = *is_agent_chip;
                let live = attached_set.contains(&bid);
                let remove_cb = on_toggle_context_block_chip.clone();
                let chip_accent = if is_agent_chip {
                    AGENT_PINK
                } else {
                    term_cyan()
                };
                let chip_bg = if is_agent_chip {
                    rgba((AGENT_PINK << 8) | 0x1E)
                } else {
                    rgba((term_cyan() << 8) | 0x18)
                };
                let chip_border = if is_agent_chip {
                    rgba((AGENT_PINK << 8) | 0x5A)
                } else {
                    rgba((term_cyan() << 8) | 0x4E)
                };
                let chip_el = div()
                    .id(ElementId::Name(
                        format!("blocks-ctx-chip-{pane_id}-{bid}").into(),
                    ))
                    .max_w(px(210.0))
                    .px_1p5()
                    .py_0p5()
                    .rounded(RADIUS_SM)
                    .bg(chip_bg)
                    .border_1()
                    .border_color(chip_border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        svg()
                            .path(if is_agent_chip {
                                "icons/sparkles.svg"
                            } else {
                                "icons/square-terminal.svg"
                            })
                            .size(px(10.0))
                            .flex_shrink_0()
                            .text_color(rgb(chip_accent)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(mono_family.clone())
                            .text_size(px(10.5))
                            .text_color(rgb(text_primary()))
                            .child(cmd.clone()),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(
                                format!("blocks-ctx-chip-x-{pane_id}-{bid}").into(),
                            ))
                            .size(px(14.0))
                            .rounded(px(3.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgba((chip_accent << 8) | 0x33)))
                            .when(live, |el| {
                                el.on_click(move |_e, w, cx| {
                                    cx.stop_propagation();
                                    remove_cb(bid, w, cx);
                                })
                            })
                            .child(
                                svg()
                                    .path("icons/x.svg")
                                    .size(px(9.5))
                                    .text_color(rgba((chip_accent << 8) | 0xCC)),
                            ),
                    );
                chips = chips.child(
                    Reveal::new(
                        ElementId::Name(format!("blocks-ctx-chip-rev-{pane_id}-{bid}").into()),
                        live || !has_attached_chips,
                    )
                    .collapse_inline()
                    .slide_x(px(4.0))
                    .enter(duration_fast(), EASE_FLUID)
                    .exit(duration_fast(), EASE_STANDARD)
                    .child(chip_el),
                );
            }
            if row_settled {
                Some(chips.into_any_element())
            } else {
                // Smooth vertical reveal/collapse for the attached chips strip.
                let est_rows = (blocks.ctx_chip_snapshots.len().div_ceil(3)).clamp(1, 3) as f32;
                let max_row_h = est_rows * 26.0 + 8.0;
                Some(
                    div()
                        .w_full()
                        .min_w_0()
                        .max_h(px(max_row_h * row_p))
                        .overflow_hidden()
                        .opacity(row_p)
                        .child(
                            div()
                                .relative()
                                .top(px((1.0 - row_p) * 4.0))
                                .child(chips),
                        )
                        .into_any_element(),
                )
            }
        } else {
            None
        };

    let attached_files_row = blocks.agent_attached_files.render_row(
        &format!("blocks-agent-file-{pane_id}"),
        agent_visual_active,
        composer_inner_px,
        on_remove_agent_file,
        window,
        cx,
    );
    let can_submit = !draft_text.trim().is_empty()
        || (agent_visual_active && !blocks.agent_attached_files.is_empty());

    let stop_visible = has_running || active_agent_busy;
    let stop_rest_bg = rgba((term_red() << 8) | 0x24);
    let stop_hover_bg = rgba((term_red() << 8) | 0x3D);
    let stop_id = ElementId::Name(format!("blocks-stop-btn-{pane_id}").into());
    let stop_tooltip = tooltip.clone();
    let stop_tooltip_click = tooltip.clone();
    let stop_label = if active_agent_busy {
        t!("terminal.blocks_agent_stop").to_string()
    } else {
        t!("terminal.blocks_stop").to_string()
    };
    let stop_label_hover = stop_label.clone();

    let run_id = ElementId::Name(format!("blocks-run-btn-{pane_id}").into());
    let run_tooltip = tooltip.clone();
    let run_tooltip_click = tooltip.clone();
    let run_label = if agent_visual_active {
        t!("terminal.blocks_agent_send").to_string()
    } else {
        t!("terminal.blocks_run").to_string()
    };

    let agent_btn_tooltip = tooltip.clone();
    let agent_btn_tooltip_click = tooltip.clone();
    let agent_btn_tip_text = t!("terminal.blocks_agent_exit_hint").to_string();

    // Smooth enter/exit transition for the Agent controls bar (Model selector +
    // Context block scope picker). Only rendered when typing `/agent`, in Agent
    // mode, or when context blocks are attached.
    let agent_bar_presence = Presence::new(
        ElementId::Name(format!("blocks-agent-bar-presence-{pane_id}").into()),
        show_agent_controls,
        duration_moderate(),
        EASE_FLUID,
    )
    .sample(window, cx);
    let agent_bar_mounted = agent_bar_presence.is_mounted();
    let agent_bar_p = agent_bar_presence.progress.clamp(0.0, 1.0);
    let agent_bar_settled = show_agent_controls && agent_bar_p >= 0.999;

    // Smooth enter/exit transition for the pinned `/agent` badge on the left of
    // the input row.
    let agent_badge_presence = Presence::new(
        ElementId::Name(format!("blocks-agent-badge-presence-{pane_id}").into()),
        agent_mode,
        duration_fast(),
        EASE_FLUID,
    )
    .sample(window, cx);

    let ctx_count = blocks.agent_context_block_ids.len();
    let ctx_btn_id = ElementId::Name(format!("blocks-ctx-trigger-{pane_id}").into());
    let ctx_btn_active = blocks.context_picker_open || ctx_count > 0;
    let ctx_btn_bg = if ctx_btn_active {
        rgba((AGENT_PINK << 8) | 0x20)
    } else {
        rgba((surface_hover() << 8) | 0x99)
    };
    let ctx_btn_hover_bg = if ctx_btn_active {
        rgba((AGENT_PINK << 8) | 0x34)
    } else {
        rgba((surface_active() << 8) | 0xFF)
    };

    let on_exit_agent_badge = on_toggle_agent_mode.clone();
    let on_exit_agent_backspace = on_toggle_agent_mode.clone();
    let on_exit_agent_esc = on_toggle_agent_mode.clone();
    let on_exit_agent_esc_key = on_toggle_agent_mode.clone();
    let on_close_ctx_esc = callbacks.on_toggle_context_picker.clone();
    let on_close_ctx_esc_key = callbacks.on_toggle_context_picker.clone();
    let on_close_model_esc = callbacks.on_toggle_model_combo.clone();
    let on_close_model_esc_key = callbacks.on_toggle_model_combo.clone();
    let ctx_picker_open_for_esc = blocks.context_picker_open;
    let model_combo_open_for_esc = blocks.model_combo_open;
    let agent_badge_id = ElementId::Name(format!("blocks-agent-badge-{pane_id}").into());
    let agent_badge_bg = rgba((AGENT_PINK << 8) | 0x22);
    let agent_badge_hover_bg = rgba((AGENT_PINK << 8) | 0x38);

    let composer = div()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px(composer_pad_x)
        .pb(composer_pad_b)
        .pt_1()
        .bg(canvas_bg_rgb)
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
                .when(!pane_active, |el| el.opacity(0.76))
                // Top rounded header cap (host + cwd + Stop/Clear controls).
                // Clipping stays local to this cap so the upward Model
                // Dropdown below is never clipped by the composer box.
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .rounded_t(RADIUS_LG)
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px(composer_inner_px)
                                .py_1()
                                .border_b_1()
                                .border_color(composer_header_border)
                                .bg(composer_header_bg)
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
                                                .bg(rgba((surface_active() << 8) | 0x80))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap_1()
                                                .flex_shrink_0()
                                                .overflow_hidden()
                                                .child(
                                                    if let Some(os_icon_path) =
                                                        os_id.and_then(crate::icons::os_icon)
                                                    {
                                                        crate::icons::color_icon(
                                                            os_icon_path,
                                                            px(12.0),
                                                        )
                                                        .into_any_element()
                                                    } else {
                                                        svg()
                                                            .path("icons/square-terminal.svg")
                                                            .size(px(11.0))
                                                            .flex_shrink_0()
                                                            .text_color(rgb(text_muted()))
                                                            .into_any_element()
                                                    },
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
                                        stop_visible,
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
                                                if active_agent_busy {
                                                    on_stop_agent(cx);
                                                } else {
                                                    on_interrupt(cx);
                                                }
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
                        ),
                )
                // Animated Agent controls bar (Model selector + Context block
                // scope picker): glides smoothly in/out on enter/exit, and
                // drops `overflow_hidden` once settled so the upward Model
                // Dropdown is never clipped.
                .when(agent_bar_mounted, |el| {
                    let bar_inner = div()
                        .w_full()
                        .min_w_0()
                        .px(composer_inner_px)
                        .py_1()
                        .border_b_1()
                        .border_color(rgba((border() << 8) | 0x80))
                        .bg(composer_agent_bar_bg)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .max_w(px(280.0))
                                .when_some(model_combo_el, |el, c| el.child(c)),
                        )
                        .child(
                            div()
                                .id(ctx_btn_id.clone())
                                .px_2()
                                .h(px(24.0))
                                .rounded(RADIUS_SM)
                                .bg(ctx_btn_bg)
                                .border_1()
                                .border_color(if ctx_btn_active {
                                    rgba((AGENT_PINK << 8) | 0x66)
                                } else {
                                    rgba((border() << 8) | 0x99)
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .with_transition(ctx_btn_id)
                                .on_click(move |_e, w, cx| {
                                    cx.stop_propagation();
                                    on_toggle_context_picker(w, cx);
                                })
                                .transition_on_hover(
                                    duration_fast(),
                                    EASE_STANDARD,
                                    move |hovered, el| {
                                        if *hovered {
                                            el.bg(ctx_btn_hover_bg)
                                        } else {
                                            el.bg(ctx_btn_bg)
                                        }
                                    },
                                )
                                .child(
                                    svg()
                                        .path("icons/layers.svg")
                                        .size(px(11.0))
                                        .text_color(rgb(if ctx_btn_active {
                                            AGENT_PINK
                                        } else {
                                            text_muted()
                                        })),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(text_primary()))
                                        .child(if ctx_count > 0 {
                                            t!(
                                                "terminal.blocks_agent_context_count",
                                                count = ctx_count
                                            )
                                            .to_string()
                                        } else {
                                            t!("terminal.blocks_agent_context_btn").to_string()
                                        }),
                                ),
                        );

                    if agent_bar_settled {
                        el.child(bar_inner)
                    } else {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .max_h(px(34.0 * agent_bar_p))
                                .overflow_hidden()
                                .opacity(agent_bar_p)
                                .child(
                                    div()
                                        .relative()
                                        .top(px((1.0 - agent_bar_p) * 4.0))
                                        .child(bar_inner),
                                ),
                        )
                    }
                })
                // Removable pills for explicitly attached context blocks
                .when_some(attached_chips_row, |el, row| el.child(row))
                // Removable badges for local files attached/pasted in Agent mode
                .when_some(attached_files_row, |el, row| el.child(row))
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
                            if complete_is_plain_tab {
                                if completion_enabled {
                                    on_accept_completion(window, cx);
                                }
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |_: &MoveRight, window, cx| {
                            if completion_enabled && has_comp_candidates {
                                let state_ref = input_for_right.read(cx);
                                let sel = state_ref.selected_range();
                                let at_end =
                                    sel.is_empty() && sel.end >= state_ref.value().len();
                                if comp_user_navigated || at_end {
                                    on_accept_completion_right(window, cx);
                                    cx.stop_propagation();
                                }
                            }
                        })
                        .capture_action(move |_: &Search, window, cx| {
                            on_open_search_action(window, cx);
                            cx.stop_propagation();
                        })
                        .capture_action(move |_: &MoveUp, window, cx| {
                            if comp_open_for_keys {
                                on_move_completion_up(-1, cx);
                                cx.stop_propagation();
                            } else if !agent_mode && !is_multiline_draft {
                                on_history_nav(true, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |_: &MoveDown, window, cx| {
                            if comp_open_for_keys {
                                on_move_completion_down(1, cx);
                                cx.stop_propagation();
                            } else if !agent_mode && !is_multiline_draft {
                                on_history_nav_down(false, window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |_: &Escape, window, cx| {
                            if comp_open_for_keys {
                                on_dismiss_completion(cx);
                                cx.stop_propagation();
                            } else if ctx_picker_open_for_esc {
                                on_close_ctx_esc(window, cx);
                                cx.stop_propagation();
                            } else if model_combo_open_for_esc {
                                on_close_model_esc(window, cx);
                                cx.stop_propagation();
                            } else if agent_mode {
                                on_exit_agent_esc(window, cx);
                                cx.stop_propagation();
                            }
                        })
                        .capture_action(move |action: &Enter, window, cx| {
                            if comp_user_navigated && !action.shift {
                                on_confirm_and_run(window, cx);
                                cx.stop_propagation();
                            }
                        })
                        // Key-down fallback for customizable Blocks shortcuts
                        // (configured in Settings → Keybinds), Right-arrow
                        // completion, Cmd/Ctrl+F search, Cmd/Ctrl+C output
                        // selection copy, and Ctrl+C interrupt.
                        .capture_key_down(move |event: &KeyDownEvent, window, cx| {
                            let m = &event.keystroke.modifiers;
                            // Backspace at position 0 (empty input or caret at
                            // start) exits Agent mode cleanly by removing the
                            // pinned `/agent` badge.
                            if agent_mode
                                && !m.control
                                && !m.alt
                                && !m.platform
                                && !m.shift
                                && event.keystroke.key.as_str() == "backspace"
                            {
                                let state_ref = input_for_keys.read(cx);
                                let sel = state_ref.selected_range();
                                if sel.is_empty() && sel.start == 0 {
                                    on_exit_agent_backspace(window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                }
                            }
                            if !m.control
                                && !m.alt
                                && !m.platform
                                && !m.shift
                                && event.keystroke.key.as_str() == "escape"
                            {
                                if ctx_picker_open_for_esc {
                                    on_close_ctx_esc_key(window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                } else if model_combo_open_for_esc {
                                    on_close_model_esc_key(window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                } else if agent_mode && !comp_open_for_keys {
                                    on_exit_agent_esc_key(window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                }
                            }
                            let is_primary_mod = if cfg!(target_os = "macos") {
                                m.platform && !m.control && !m.alt && !m.shift
                            } else {
                                m.control && !m.platform && !m.alt && !m.shift
                            };
                            if is_primary_mod && event.keystroke.key.as_str() == "f" {
                                on_open_search_key(window, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.complete,
                                &event.keystroke,
                            ) {
                                if completion_enabled
                                    && (comp_open_for_keys || has_comp_candidates)
                                {
                                    on_accept_completion_key(window, cx);
                                }
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if !m.control
                                && !m.alt
                                && !m.platform
                                && !m.shift
                                && event.keystroke.key.as_str() == "right"
                                && completion_enabled
                                && has_comp_candidates
                            {
                                let state_ref = input_for_keys.read(cx);
                                let sel = state_ref.selected_range();
                                let at_end =
                                    sel.is_empty() && sel.end >= state_ref.value().len();
                                if comp_user_navigated || at_end {
                                    on_accept_completion_key(window, cx);
                                    window.prevent_default();
                                    cx.stop_propagation();
                                    return;
                                }
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.select_prev,
                                &event.keystroke,
                            ) {
                                on_select_adj_block(-1, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.select_next,
                                &event.keystroke,
                            ) {
                                on_select_adj_block(1, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.toggle_block,
                                &event.keystroke,
                            ) {
                                on_toggle_sel_block(cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.rerun_block,
                                &event.keystroke,
                            ) {
                                on_rerun_sel_block(cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.copy_block,
                                &event.keystroke,
                            ) {
                                on_copy_sel_block(cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
                            }
                            if crate::keybinds::BlocksKeybinds::matches(
                                &blocks_kb.clear,
                                &event.keystroke,
                            ) {
                                on_clear_key(window, cx);
                                window.prevent_default();
                                cx.stop_propagation();
                                return;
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
                            if m.control
                                && !m.alt
                                && !m.platform
                                && !m.shift
                                && event.keystroke.key.as_str() == "c"
                            {
                                let empty = input_for_keys.read(cx).value().is_empty();
                                if empty || has_running {
                                    on_interrupt_key(cx);
                                    cx.stop_propagation();
                                }
                            }
                        })
                        .child(if agent_badge_presence.is_mounted() {
                            let bp = agent_badge_presence.progress.clamp(0.0, 1.0);
                            div()
                                .id(agent_badge_id.clone())
                                .mt(px(1.0))
                                .px_1p5()
                                .h(px(21.0))
                                .rounded(RADIUS_SM)
                                .bg(agent_badge_bg)
                                .border_1()
                                .border_color(rgba((AGENT_PINK << 8) | 0x6E))
                                .opacity(bp)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .with_transition(agent_badge_id)
                                .on_hover(move |hovered, w, cx| {
                                    if let Some(t) = &agent_btn_tooltip {
                                        if *hovered {
                                            t.update(cx, |ctrl, cx| {
                                                ctrl.show(
                                                    agent_btn_tip_text.clone(),
                                                    w.mouse_position(),
                                                    cx,
                                                );
                                            });
                                        } else {
                                            t.update(cx, |ctrl, cx| ctrl.hide(cx));
                                        }
                                    }
                                })
                                .on_click(move |_e, w, cx| {
                                    if let Some(t) = &agent_btn_tooltip_click {
                                        t.update(cx, |ctrl, cx| ctrl.dismiss(cx));
                                    }
                                    cx.stop_propagation();
                                    on_exit_agent_badge(w, cx);
                                })
                                .transition_on_hover(
                                    duration_fast(),
                                    EASE_STANDARD,
                                    move |hovered, el| {
                                        if *hovered {
                                            el.bg(agent_badge_hover_bg)
                                        } else {
                                            el.bg(agent_badge_bg)
                                        }
                                    },
                                )
                                .child(
                                    svg()
                                        .path("icons/sparkles.svg")
                                        .size(px(11.0))
                                        .text_color(rgb(AGENT_PINK)),
                                )
                                .child(
                                    div()
                                        .font_family(mono_family.clone())
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(AGENT_PINK))
                                        .child("/agent"),
                                )
                                .child(
                                    svg()
                                        .path("icons/x.svg")
                                        .size(px(9.5))
                                        .text_color(rgba((AGENT_PINK << 8) | 0xBB)),
                                )
                                .into_any_element()
                        } else if draft_starts_agent {
                            div()
                                .pt(px(3.0))
                                .flex_shrink_0()
                                .child(
                                    svg()
                                        .path("icons/sparkles.svg")
                                        .size(px(13.0))
                                        .text_color(rgb(if pane_active {
                                            AGENT_PINK
                                        } else {
                                            text_muted()
                                        })),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .pt(px(2.0))
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(if pane_active {
                                    text_muted()
                                } else {
                                    text_muted()
                                }))
                                .flex_shrink_0()
                                .child("❯")
                                .into_any_element()
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .when(!agent_mode, |el| el.font_family(mono_family.clone()))
                                .child(crate::clipboard::attach_textarea_paste_with_files(
                                    Textarea::new(input_state)
                                        .appearance(false)
                                        .bordered(false)
                                        .with_size(Size::Small),
                                    input_state.clone(),
                                    if agent_visual_active {
                                        crate::clipboard::PasteContext::AiChat
                                    } else {
                                        crate::clipboard::PasteContext::Shell
                                    },
                                    None,
                                    agent_visual_active.then_some(on_add_agent_files),
                                )),
                        )
                        .child(
                            Reveal::new(
                                ElementId::Name(format!("blocks-attach-rev-{pane_id}").into()),
                                agent_visual_active,
                            )
                            .collapse_inline()
                            .slide_x(px(4.0))
                            .enter(duration_fast(), EASE_FLUID)
                            .exit(duration_fast(), EASE_STANDARD)
                            .child(block_action_icon(
                                ElementId::Name(format!("blocks-attach-btn-{pane_id}").into()),
                                "icons/paperclip.svg",
                                AGENT_PINK,
                                t!("ai_panel.attach_file").to_string(),
                                tooltip.clone(),
                                move |w, cx| on_pick_agent_files(w, cx),
                            )),
                        )
                        .child({
                            let mut send_btn = Button::new(run_id)
                                .icon("icons/send-horizontal.svg")
                                .primary()
                                .size_6()
                                .flex_shrink_0()
                                .centered(true)
                                .disabled(!can_submit)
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
                                });
                            if agent_visual_active {
                                send_btn = send_btn
                                    .bg((AGENT_PINK << 8) | 0xCC)
                                    .bg_hover((AGENT_PINK << 8) | 0xE6)
                                    .bg_selected((AGENT_PINK << 8) | 0xA8)
                                    .bg_disabled((AGENT_PINK << 8) | 0x33)
                                    .border_color((AGENT_PINK << 8) | 0xEE)
                                    .icon_color(if !can_submit {
                                        (AGENT_PINK << 8) | 0x88
                                    } else {
                                        text_primary()
                                    });
                            }
                            send_btn
                        }),
                ),
        );

    // Choreographed 3-layer Blocks mode enter/exit transition:
    // 1. Backdrop veil ramps smoothly (`0..0.72`) so the classic PTY cleanly
    //    yields without abrupt snap or muddy double-exposure text overlap.
    // 2. Block feed glides softly in right behind the veil (`0.15..1.0`, 18px)
    //    inside a permanent wrapper (never swapped at `p >= 0.999`).
    // 3. Bottom command dock rises smoothly up from the bottom edge (`36px`).
    let p = transition_p.clamp(0.0, 1.0);
    let settled = p >= 0.999;
    let backdrop_alpha = if settled {
        1.0
    } else {
        (p / 0.72).clamp(0.0, 1.0)
    };
    let feed_p = if settled {
        1.0
    } else {
        ((p - 0.15) / 0.85).clamp(0.0, 1.0)
    };
    let composer_p = if settled {
        1.0
    } else {
        ((p - 0.05) / 0.95).clamp(0.0, 1.0)
    };
    let canvas_bg_hsla: Hsla = canvas_bg_rgb.into();
    let root_bg = Hsla {
        a: canvas_bg_hsla.a * backdrop_alpha,
        ..canvas_bg_hsla
    };

    let blocks_wrap = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .relative()
        .when(!settled, |el| {
            el.top(px((1.0 - feed_p) * 18.0)).opacity(feed_p)
        })
        .child(blocks_body)
        .when_some(sticky_search_overlay, |el, overlay| el.child(overlay))
        .into_any_element();
    let composer_wrap = div()
        .relative()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .when(!settled, |el| {
            el.top(px((1.0 - composer_p) * 36.0)).opacity(composer_p)
        })
        .when_some(comp_popup, |el, popup| el.child(popup))
        .when_some(context_popup, |el, popup| el.child(popup))
        .child(composer)
        .into_any_element();

    let on_mod_changed_root = callbacks.on_link_modifier_changed.clone();
    let has_hovered_link = blocks.hovered_link.is_some();

    div()
        .size_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(root_bg)
        .overflow_hidden()
        .when(has_hovered_link, |el| {
            el.on_modifiers_changed(move |event: &ModifiersChangedEvent, _window, cx| {
                let held = is_link_modifier(&event.modifiers);
                if held != link_mod_held {
                    on_mod_changed_root(held, cx);
                }
            })
        })
        .child(blocks_wrap)
        .child(composer_wrap)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_command_block(
    pane_id: u64,
    block: &CommandBlock,
    agent_view: Option<Entity<super::block_agent::BlockAgentView>>,
    is_active_agent_block: bool,
    is_attached_context: bool,
    select_p: f32,
    multi_pane: bool,
    pane_active: bool,
    is_local: bool,
    fallback_cwd: &str,
    local_home: Option<&std::path::Path>,
    block_sel: Option<&BlockOutputSelection>,
    block_hovered_link: Option<&HoveredOutputLink>,
    link_mod_held: bool,
    search: BlocksSearchState<'_>,
    has_inline_search: bool,
    block_top_y: f32,
    header_h: f32,
    scroll_top: f32,
    viewport_h: f32,
    wrap_cols: usize,
    render_cache: &mut HashMap<u64, CachedBlockOutput>,
    line_layout_cache: &mut HashMap<u64, CachedLineLayout>,
    mono_family: &str,
    font_size: Pixels,
    tooltip: Option<Entity<TooltipController>>,
    callbacks: &BlocksRenderCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let block_id = block.id;
    let agent_meta = agent_view.as_ref().map(|ent| {
        let v = ent.read(cx);
        (v.awaiting_approval_count(), v.user_turn_count(), v.is_busy())
    });
    let awaiting_approvals = agent_meta.map_or(0, |(a, _, _)| a);
    let is_agent_block = block.kind == BlockKind::Agent;
    let accent = if awaiting_approvals > 0 {
        term_yellow()
    } else {
        match block.status {
            BlockStatus::Running => input_border_focused(),
            BlockStatus::Success => term_green(),
            BlockStatus::Failed(_) => term_red(),
            BlockStatus::Done => border(),
        }
    };
    // Clean monochrome elevation ladder (色阶) for block differentiation:
    // - Feed canvas:       `bg_base`       (Step 1)
    // - Shell output well: `input_bg`      (Step 0 — darkest recessed pane)
    // - Agent block body:  `command_bg`    (Step 2 — lifted neutral slate)
    // - Block header bar:  `surface_hover` (Step 3 — crisp neutral bar)
    // - Tool cards inside: `surface_hover` (Step 3 — floats above Agent body)
    // Soft pink (`AGENT_PINK`) is reserved purely for Agent controls & badges.
    let rest_border: Hsla = if is_active_agent_block && pane_active {
        rgba((AGENT_PINK << 8) | 0x7A).into()
    } else if is_attached_context && pane_active {
        rgba((AGENT_PINK << 8) | 0x66).into()
    } else if pane_active {
        rgba((border() << 8) | 0xDD).into()
    } else {
        rgba((border() << 8) | 0x66).into()
    };
    let selected_border: Hsla = if is_agent_block {
        rgba((AGENT_PINK << 8) | 0xAA).into()
    } else {
        rgba((input_border_hover() << 8) | 0xFF).into()
    };
    let rest_bg: Hsla = if is_agent_block {
        rgba((command_bg() << 8) | if pane_active { 0xFA } else { 0xBA }).into()
    } else {
        rgba((input_bg() << 8) | if pane_active { 0xFA } else { 0xBA }).into()
    };
    let selected_bg: Hsla = if is_agent_block {
        rgb(command_bg()).into()
    } else {
        rgb(input_bg()).into()
    };
    let card_border_color = lerp_hsla(rest_border, selected_border, select_p);
    let card_bg_color = lerp_hsla(rest_bg, selected_bg, select_p);
    let header_rest_bg: Hsla =
        rgba((surface_hover() << 8) | if pane_active { 0xF5 } else { 0xA8 }).into();
    let header_hover_bg: Hsla = rgb(surface_active()).into();
    let header_divider_color: Hsla = rgba((border() << 8) | 0xCC).into();
    let card_px = if multi_pane { px(10.0) } else { px(12.0) };

    let is_search_target = search.target_block_id == Some(block_id);
    let block_query = if is_search_target { search.query } else { "" };
    let filter_active = is_search_target && search.filter_only && !block_query.is_empty();

    // Smooth expand/collapse presence (drives both output morph and subtle
    // leading chevron rotation 0° → 90°). While per-block search is open on
    // this block, keep it expanded so the inline search bar stays accessible.
    let expand_sample = Presence::new(
        ElementId::Name(format!("blocks-expand-{pane_id}-{block_id}").into()),
        !block.collapsed || has_inline_search,
        duration_moderate(),
        EASE_FLUID,
    )
    .sample(window, cx);
    let expand_p = expand_sample.progress;

    let status_chip: Option<AnyElement> = if awaiting_approvals > 0 {
        let amber = rgba((term_yellow() << 8) | 0xCC);
        Some(
            div()
                .px_1p5()
                .py_0p5()
                .rounded(RADIUS_SM)
                .bg(rgba((term_yellow() << 8) | 0x16))
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(div().size(px(5.0)).rounded_full().bg(amber))
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(amber)
                        .child(t!("terminal.blocks_agent_needs_approval").to_string()),
                )
                .into_any_element(),
        )
    } else {
        match block.status {
            BlockStatus::Running => Some(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(RADIUS_SM)
                    .bg(rgba((accent << 8) | 0x20))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(crate::components::progress::neural_matrix_loader(
                        ElementId::Name(format!("blocks-running-{pane_id}-{block_id}").into()),
                        10.0,
                        accent,
                    ))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(accent))
                            .child(t!("terminal.blocks_running").to_string()),
                    )
                    .into_any_element(),
            ),
            BlockStatus::Success => Some(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(RADIUS_SM)
                    .bg(rgba((term_green() << 8) | 0x20))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .text_size(px(10.0))
                    .text_color(rgb(term_green()))
                    .child(
                        svg()
                            .path("icons/check.svg")
                            .size(px(10.5))
                            .flex_shrink_0()
                            .text_color(rgb(term_green())),
                    )
                    .when(agent_view.is_none(), |el| el.child("0"))
                    .into_any_element(),
            ),
            BlockStatus::Failed(code) => Some(
                div()
                    .px_1p5()
                    .py_0p5()
                    .rounded(RADIUS_SM)
                    .bg(rgba((term_red() << 8) | 0x24))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .text_size(px(10.0))
                    .text_color(rgb(term_red()))
                    .child(
                        svg()
                            .path("icons/x.svg")
                            .size(px(10.5))
                            .flex_shrink_0()
                            .text_color(rgb(term_red())),
                    )
                    .when(agent_view.is_none(), |el| el.child(code.to_string()))
                    .into_any_element(),
            ),
            BlockStatus::Done => None,
        }
    };

    let cmd_for_copy = block.command.clone();
    let cmd_for_rerun = block.command.clone();
    let on_copy_cmd = callbacks.on_copy_command.clone();
    let on_copy_out = callbacks.on_copy_output.clone();
    let on_rerun = callbacks.on_rerun.clone();
    let on_toggle_collapse = callbacks.on_toggle_collapse.clone();
    let on_select = callbacks.on_select_block.clone();
    let on_select_header = callbacks.on_select_block.clone();
    let on_output_selection = callbacks.on_output_selection.clone();
    let on_hover_link = callbacks.on_hover_link.clone();
    let on_open_link = callbacks.on_open_link.clone();

    let total_lines = block.lines.len();
    let (filtered_refs, total_matched_lines): (Vec<&BlockLine>, usize) = if filter_active {
        let mut matched: Vec<&BlockLine> = Vec::new();
        for line in &block.lines {
            if line_matches_query(line, block_query) {
                matched.push(line);
            }
        }
        let count = matched.len();
        (matched, count)
    } else {
        (block.lines.iter().collect(), 0)
    };

    let line_h = f32::from(font_size) * 1.38;
    let min_expanded_h = if has_inline_search {
        MIN_SEARCH_OUTPUT_H
    } else {
        MIN_EXPANDED_OUTPUT_H
    };
    let estimated_content_h = if filtered_refs.is_empty() {
        min_expanded_h
    } else {
        let extra = if filter_active { 20.0 } else { 0.0 }
            + if has_inline_search { 30.0 } else { 0.0 };
        (filtered_refs.len() as f32 * line_h + 16.0 + extra)
            .clamp(min_expanded_h, 1200.0)
    };

    let collapsed_summary_text = if let Some((_, turns, _)) = agent_meta {
        t!("terminal.blocks_agent_turns_hidden", count = turns.max(1)).to_string()
    } else {
        t!("terminal.blocks_lines_hidden", count = total_lines).to_string()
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
            .child(collapsed_summary_text.clone())
    };

    let on_toggle_context_block = callbacks.on_toggle_context_block.clone();

    let output_area: AnyElement = if !expand_sample.is_mounted() {
        collapsed_summary(1.0).into_any_element()
    } else {
        let inner_output: AnyElement = if let Some(agent_entity) = agent_view {
            div()
                .w_full()
                .min_w_0()
                .child(agent_entity)
                .into_any_element()
        } else if filtered_refs.is_empty() {
            let label = if filter_active {
                t!(
                    "terminal.blocks_search_matched_lines",
                    matched = 0usize,
                    total = total_lines
                )
                .to_string()
            } else if block.status == BlockStatus::Running {
                "…".to_string()
            } else {
                t!("terminal.blocks_no_output").to_string()
            };
            div()
                .w_full()
                .min_w_0()
                .min_h(px(min_expanded_h))
                .px_3()
                .when(has_inline_search, |el| el.pt(px(36.0)).pb_2())
                .flex()
                .items_center()
                .text_size(px(11.0))
                .text_color(rgb(text_muted()))
                .child(label)
                .into_any_element()
        } else {
            let selection_bg: Hsla = rgba((input_border_focused() << 8) | 0x78).into();
            let is_dragging = block_sel.is_some_and(|s| s.dragging);

            let base_cwd = if !block.cwd.is_empty() {
                block.cwd.as_str()
            } else {
                fallback_cwd
            };
            let filter_key = if filter_active { block_query } else { "" };
            let pad_y_px: f32 = if multi_pane { 6.0 } else { 8.0 };
            let pad_top_px: f32 = if has_inline_search { 44.0 } else { pad_y_px };
            let filter_banner_h: f32 = if filter_active { 18.0 } else { 0.0 };

            // Outer-scroll-driven virtual line windowing for large blocks:
            // renders ALL lines without truncation while shaping only the
            // lines overlapping the viewport + overscan margin.
            let line_h_tenths = (line_h * 10.0).round() as u32;
            let (vis_range, top_spacer_h, bottom_spacer_h) =
                if filtered_refs.len() > VIRTUAL_LINE_THRESHOLD {
                    let needs_rebuild = !line_layout_cache.get(&block_id).is_some_and(|c| {
                        c.output_rev == block.output_rev
                            && c.filter_key == filter_key
                            && c.wrap_cols == wrap_cols
                            && c.line_h_tenths == line_h_tenths
                            && c.y_offsets.len() == filtered_refs.len() + 1
                    });
                    if needs_rebuild {
                        let y_offsets = build_line_y_offsets(&filtered_refs, wrap_cols, line_h);
                        line_layout_cache.insert(
                            block_id,
                            CachedLineLayout {
                                output_rev: block.output_rev,
                                filter_key: filter_key.to_string(),
                                wrap_cols,
                                line_h_tenths,
                                y_offsets,
                            },
                        );
                    }
                    let y_offsets = &line_layout_cache[&block_id].y_offsets;
                    let total_h = *y_offsets.last().unwrap_or(&0.0);
                    let output_origin_y = block_top_y + header_h + pad_top_px + filter_banner_h;
                    let eff_view_h = if viewport_h > 1.0 { viewport_h } else { 900.0 };
                    let rel_top = (scroll_top - VIRTUAL_OVERSCAN_PX - output_origin_y).max(0.0);
                    let rel_bottom =
                        (scroll_top + eff_view_h + VIRTUAL_OVERSCAN_PX - output_origin_y).max(0.0);
                    let pinned = block_sel
                        .filter(|s| s.dragging)
                        .map(|s| s.line_range.clone());
                    let range =
                        compute_virtual_line_window(y_offsets, rel_top, rel_bottom, pinned);
                    let top_h = y_offsets.get(range.start).copied().unwrap_or(0.0);
                    let end_y = y_offsets.get(range.end).copied().unwrap_or(total_h);
                    let bot_h = (total_h - end_y).max(0.0);
                    (range, top_h, bot_h)
                } else {
                    (0..filtered_refs.len(), 0.0, 0.0)
                };

            let visible_lines = &filtered_refs[vis_range.clone()];
            let sel_range = block_sel
                .filter(|s| !s.is_empty() && s.line_range == vis_range)
                .map(BlockOutputSelection::range);

            let (full_text, raw_runs, links) = cached_block_output(
                render_cache,
                block.id,
                block.output_rev,
                vis_range.start,
                vis_range.end,
                is_local,
                base_cwd,
                filter_key,
                local_home,
                visible_lines,
            );

            let hovered_range = block_hovered_link
                .map(|h| h.range.clone())
                .filter(|r| r.end <= full_text.len());
            let link_accent: Hsla = rgb(input_border_focused()).into();
            let link_subtle_underline: Hsla = rgba((text_muted() << 8) | 0x99).into();

            let mut highlights = raw_runs;
            if let Some(link_range) = hovered_range {
                highlights = apply_highlight_overlay(
                    highlights,
                    full_text.len(),
                    link_range,
                    |style| {
                        if link_mod_held {
                            style.color = Some(link_accent);
                            style.underline = Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(link_accent),
                                wavy: false,
                            });
                        } else {
                            style.underline = Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(link_subtle_underline),
                                wavy: false,
                            });
                        }
                    },
                );
            }
            if !block_query.is_empty() {
                let occ_offset = if vis_range.start > 0 {
                    filtered_refs[..vis_range.start]
                        .iter()
                        .map(|line| {
                            find_case_insensitive_ranges(&line.plain_text(), block_query).len()
                        })
                        .sum::<usize>()
                } else {
                    0
                };
                let match_ranges = find_case_insensitive_ranges(full_text.as_ref(), block_query);
                let match_bg: Hsla = rgba((term_yellow() << 8) | 0x44).into();
                let active_bg: Hsla = rgba((term_yellow() << 8) | 0xCC).into();
                let active_fg: Hsla = rgb(0x111111).into();
                let active_occ = search
                    .active_hit
                    .filter(|(bid, _)| *bid == block_id)
                    .map(|(_, occ)| occ);
                for (local_idx, mr) in match_ranges.into_iter().enumerate() {
                    let is_active = active_occ == Some(occ_offset + local_idx);
                    highlights = apply_highlight_overlay(
                        highlights,
                        full_text.len(),
                        mr,
                        |style| {
                            if is_active {
                                style.background_color = Some(active_bg);
                                style.color = Some(active_fg);
                            } else {
                                style.background_color = Some(match_bg);
                            }
                        },
                    );
                }
            }
            if let Some(sel) = sel_range {
                highlights = apply_highlight_overlay(
                    highlights,
                    full_text.len(),
                    sel,
                    |style| {
                        style.background_color = Some(selection_bg);
                    },
                );
            }

            let styled = StyledText::new(full_text.clone()).with_highlights(highlights);

            let selectable = BlockSelectableOutput {
                block_id,
                line_range: vis_range,
                text: full_text,
                styled,
                dragging: is_dragging,
                links,
                hovered_link: block_hovered_link.cloned(),
                link_mod_held,
                on_selection: on_output_selection,
                on_hover_link,
                on_open_link,
            };

            let mut box_el = div()
                .flex_1()
                .min_w_0()
                .min_h(px(min_expanded_h))
                .overflow_hidden()
                .px(card_px)
                .pb(px(pad_y_px))
                .pt(px(pad_top_px))
                .flex()
                .flex_col()
                .font_family(mono_family.to_string())
                .text_size(font_size)
                .line_height(font_size * 1.38)
                .text_color(rgb(term_fg()));

            if filter_active {
                box_el = box_el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pb_1()
                        .text_size(px(10.5))
                        .text_color(rgb(input_border_focused()))
                        .truncate()
                        .child(
                            t!(
                                "terminal.blocks_search_matched_lines",
                                matched = total_matched_lines,
                                total = total_lines
                            )
                            .to_string(),
                        ),
                );
            }

            if top_spacer_h > 0.5 {
                box_el = box_el.child(div().w_full().h(px(top_spacer_h)).flex_shrink_0());
            }
            box_el = box_el.child(selectable);
            if bottom_spacer_h > 0.5 {
                box_el = box_el.child(div().w_full().h(px(bottom_spacer_h)).flex_shrink_0());
            }
            // Pure neutral recessed luminance step (`input_bg`) separates shell
            // command output from the elevated header bar without colored rails.
            box_el.bg(rgb(input_bg())).into_any_element()
        };

        if expand_p >= 0.999 {
            div()
                .relative()
                .w_full()
                .min_w_0()
                .min_h(px(min_expanded_h))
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
        .relative()
        .w_full()
        .min_w_0()
        .rounded(RADIUS_LG)
        .bg(card_bg_color)
        .border_1()
        .border_color(card_border_color)
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, move |_e, _w, cx| {
            on_select(block_id, cx);
        })
        // Main block column (header + output)
        .child(
            div()
                .w_full()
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
                        .border_color(header_divider_color)
                        .bg(header_rest_bg)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .with_transition(header_elem_id)
                        .on_click(move |_e, w, cx| {
                            cx.stop_propagation();
                            on_select_header(block_id, cx);
                            on_toggle_collapse(block_id, w, cx);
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
                                .child(if block.kind == BlockKind::Agent {
                                    div()
                                        .px_1p5()
                                        .py(px(1.0))
                                        .rounded(RADIUS_SM)
                                        .bg(rgba((AGENT_PINK << 8) | 0x1F))
                                        .border_1()
                                        .border_color(rgba((AGENT_PINK << 8) | 0x55))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .child(
                                            svg()
                                                .path("icons/sparkles.svg")
                                                .size(px(10.5))
                                                .flex_shrink_0()
                                                .text_color(rgb(AGENT_PINK)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(AGENT_PINK))
                                                .child("Agent"),
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(match block.status {
                                            BlockStatus::Failed(_) => term_red(),
                                            _ => text_muted(),
                                        }))
                                        .flex_shrink_0()
                                        .child("❯")
                                        .into_any_element()
                                })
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
                                .when(is_active_agent_block, |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(RADIUS_SM)
                                            .bg(rgba((AGENT_PINK << 8) | 0x20))
                                            .border_1()
                                            .border_color(rgba((AGENT_PINK << 8) | 0x55))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(AGENT_PINK))
                                            .child(t!("terminal.blocks_agent_active").to_string()),
                                    )
                                })
                                .when_some(status_chip, |el, chip| el.child(chip))
                                .when(!is_active_agent_block, |el| {
                                    let tip = if is_attached_context {
                                        t!("terminal.blocks_agent_remove_context").to_string()
                                    } else {
                                        t!("terminal.blocks_agent_add_context").to_string()
                                    };
                                    el.child(
                                        block_action_icon(
                                            ElementId::Name(
                                                format!("blocks-ctx-toggle-{pane_id}-{block_id}")
                                                    .into(),
                                            ),
                                            "icons/layers.svg",
                                            AGENT_PINK,
                                            tip,
                                            tooltip.clone(),
                                            move |w, cx| on_toggle_context_block(block_id, w, cx),
                                        )
                                        .active(is_attached_context),
                                    )
                                })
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
                                    move |_w, cx| on_copy_out(block_id, cx),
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

#[allow(clippy::too_many_arguments)]
fn cached_block_output(
    cache: &mut HashMap<u64, CachedBlockOutput>,
    block_id: u64,
    output_rev: u64,
    vis_start: usize,
    vis_end: usize,
    is_local: bool,
    base_cwd: &str,
    filter_key: &str,
    local_home: Option<&std::path::Path>,
    lines: &[&BlockLine],
) -> (
    SharedString,
    Vec<(Range<usize>, HighlightStyle)>,
    Arc<Vec<OutputLink>>,
) {
    if let Some(entry) = cache.get(&block_id)
        && entry.output_rev == output_rev
        && entry.vis_start == vis_start
        && entry.vis_end == vis_end
        && entry.is_local == is_local
        && entry.base_cwd == base_cwd
        && entry.filter_key == filter_key
    {
        return (
            entry.full_text.clone(),
            entry.base_runs.clone(),
            entry.links.clone(),
        );
    }
    let (full_text, base_runs, osc8_links) = build_output_text_and_runs(lines);
    let ctx = LinkDetectContext {
        is_local,
        base_cwd: (!base_cwd.is_empty()).then_some(base_cwd),
        local_home,
    };
    let links = Arc::new(detect_output_links(full_text.as_ref(), &osc8_links, &ctx));
    cache.insert(
        block_id,
        CachedBlockOutput {
            output_rev,
            vis_start,
            vis_end,
            is_local,
            base_cwd: base_cwd.to_string(),
            filter_key: filter_key.to_string(),
            full_text: full_text.clone(),
            base_runs: base_runs.clone(),
            links: links.clone(),
        },
    );
    (full_text, base_runs, links)
}

/// Build one multi-line `SharedString`, sorted non-overlapping ANSI
/// `HighlightStyle` runs, and merged OSC 8 hyperlink ranges from `BlockLine`s.
fn build_output_text_and_runs(
    lines: &[&BlockLine],
) -> (
    SharedString,
    Vec<(Range<usize>, HighlightStyle)>,
    Vec<(Range<usize>, String)>,
) {
    let mut text = String::new();
    let mut raw_runs: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut osc8_links: Vec<(Range<usize>, String)> = Vec::new();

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
            if let Some(uri) = &span.hyperlink {
                if let Some((prev_range, prev_uri)) = osc8_links.last_mut()
                    && prev_range.end == start
                    && prev_uri == uri
                {
                    prev_range.end = end;
                } else {
                    osc8_links.push((start..end, uri.clone()));
                }
            }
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

    (SharedString::from(text), raw_runs, osc8_links)
}

/// Overlay a style mutation across `overlay` onto sorted, non-overlapping
/// `runs` spanning `0..text_len`, preserving existing ANSI attributes.
fn apply_highlight_overlay(
    runs: Vec<(Range<usize>, HighlightStyle)>,
    text_len: usize,
    overlay: Range<usize>,
    mut apply: impl FnMut(&mut HighlightStyle),
) -> Vec<(Range<usize>, HighlightStyle)> {
    let ov_start = overlay.start.min(text_len);
    let ov_end = overlay.end.min(text_len);
    if ov_start >= ov_end {
        return runs;
    }

    let mut merged: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(runs.len() + 4);
    let mut cursor = 0usize;

    let push_gap = |merged: &mut Vec<(Range<usize>, HighlightStyle)>,
                    apply: &mut dyn FnMut(&mut HighlightStyle),
                    gap_start: usize,
                    gap_end: usize| {
        if gap_start >= gap_end {
            return;
        }
        let s = gap_start.max(ov_start);
        let e = gap_end.min(ov_end);
        if s < e {
            let mut style = HighlightStyle::default();
            apply(&mut style);
            merged.push((s..e, style));
        }
    };

    for (range, style) in runs {
        if range.start > cursor {
            push_gap(&mut merged, &mut apply, cursor, range.start);
        }
        if range.end <= ov_start || range.start >= ov_end {
            merged.push((range.clone(), style));
        } else {
            if range.start < ov_start {
                merged.push((range.start..ov_start, style));
            }
            let s = range.start.max(ov_start);
            let e = range.end.min(ov_end);
            if s < e {
                let mut overlaid = style;
                apply(&mut overlaid);
                merged.push((s..e, overlaid));
            }
            if ov_end < range.end {
                merged.push((ov_end..range.end, style));
            }
        }
        cursor = range.end;
    }
    if cursor < text_len {
        push_gap(&mut merged, &mut apply, cursor, text_len);
    }

    merged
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
/// double-click word, triple-click line selection, clickable link hover
/// tracking, and Cmd/Ctrl+click opening.
struct BlockSelectableOutput {
    block_id: u64,
    line_range: Range<usize>,
    text: SharedString,
    styled: StyledText,
    dragging: bool,
    links: Arc<Vec<OutputLink>>,
    hovered_link: Option<HoveredOutputLink>,
    link_mod_held: bool,
    on_selection: Rc<dyn Fn(BlockOutputSelEvent, &mut Window, &mut App)>,
    on_hover_link: Rc<dyn Fn(u64, Option<HoveredOutputLink>, Point<Pixels>, bool, &mut App)>,
    on_open_link: Rc<dyn Fn(OutputLinkTarget, &mut App)>,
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
        let cursor = if self.hovered_link.is_some() && self.link_mod_held {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor, hitbox);
        self.styled
            .paint(id, inspector_id, bounds, &mut (), &mut (), window, cx);

        let layout = self.styled.layout().clone();
        let text = self.text.clone();
        let block_id = self.block_id;
        let dragging = self.dragging;
        // Share live drag state across MouseDown / MouseMove / MouseUp within
        // the same frame so fast drags or same-frame mouse-down + move + up
        // sequences are never dropped waiting for the next paint cycle.
        let live_drag = Rc::new(Cell::new(dragging));
        let live_drag_down = live_drag.clone();

        // Left mouse-down: Cmd/Ctrl+click on a detected link opens it;
        // otherwise start drag / double-click word / triple-click line selection.
        let hitbox_down = hitbox.clone();
        let layout_down = layout.clone();
        let text_down = text.clone();
        let line_range_down = self.line_range.clone();
        let links_down = self.links.clone();
        let cb_down = self.on_selection.clone();
        let cb_open = self.on_open_link.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            if !hitbox_down.is_hovered(window) {
                return;
            }
            if is_link_modifier(&event.modifiers)
                && !links_down.is_empty()
                && let Ok(idx) = layout_down.index_for_position(event.position)
                && let Some(link) = link_at_offset(&links_down, idx)
            {
                cx.stop_propagation();
                cb_open(link.target.clone(), cx);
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
            live_drag_down.set(start_drag);
            cx.stop_propagation();
            cb_down(
                BlockOutputSelEvent::Begin {
                    block_id,
                    line_range: line_range_down.clone(),
                    anchor,
                    head,
                    dragging: start_drag,
                    text: text_down.clone(),
                },
                window,
                cx,
            );
        });

        // Track link hover while not dragging a text selection.
        if !dragging && (!self.links.is_empty() || self.hovered_link.is_some()) {
            let hitbox_hover = hitbox.clone();
            let layout_hover = layout.clone();
            let links_hover = self.links.clone();
            let prev_hovered = self.hovered_link.clone();
            let prev_mod = self.link_mod_held;
            let cb_hover = self.on_hover_link.clone();
            let live_drag_hover = live_drag.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || live_drag_hover.get() {
                    return;
                }
                let mod_held = is_link_modifier(&event.modifiers);
                if hitbox_hover.is_hovered(window) {
                    let next = layout_hover
                        .index_for_position(event.position)
                        .ok()
                        .and_then(|idx| link_at_offset(&links_hover, idx))
                        .map(|link| HoveredOutputLink {
                            block_id,
                            range: link.range.clone(),
                            target: link.target.clone(),
                        });
                    if next != prev_hovered || (next.is_some() && mod_held != prev_mod) {
                        cb_hover(block_id, next, event.position, mod_held, cx);
                    }
                } else if prev_hovered.is_some() {
                    cb_hover(block_id, None, event.position, mod_held, cx);
                }
            });
        }

        let layout_move = layout;
        let text_len = text.len();
        let cb_move = self.on_selection.clone();
        let live_drag_move = live_drag.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !live_drag_move.get() {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) && !event.dragging() {
                live_drag_move.set(false);
                cb_move(BlockOutputSelEvent::End { block_id }, window, cx);
                return;
            }
            let idx = layout_move
                .index_for_position(event.position)
                .unwrap_or_else(|i| i)
                .min(text_len);
            cb_move(BlockOutputSelEvent::Drag { block_id, head: idx }, window, cx);
        });

        let cb_up = self.on_selection.clone();
        let live_drag_up = live_drag;
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !live_drag_up.get()
            {
                return;
            }
            live_drag_up.set(false);
            cb_up(BlockOutputSelEvent::End { block_id }, window, cx);
        });
    }
}

// ---------------------------------------------------------------------------
// Animated Context Picker checklist row
// ---------------------------------------------------------------------------

#[derive(IntoElement)]
struct ContextPickerRow {
    id: ElementId,
    row_h: f32,
    bottom_gap: f32,
    checked: bool,
    interactive: bool,
    is_agent_blk: bool,
    kind_accent: u32,
    index_label: String,
    cmd: String,
    meta_label: String,
    mono_family: String,
    on_toggle: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl RenderOnce for ContextPickerRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover_key = ElementId::NamedChild(self.id.clone().into(), "__ctx_row_hover".into());
        let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx);
        let view_id = window.current_view();

        let hover_anim_key = ElementId::NamedChild(self.id.clone().into(), "__ctx_row_hov_t".into());
        let hover_t = Presence::new(hover_anim_key, is_hovered, duration_fast(), EASE_STANDARD)
            .sample(window, cx)
            .progress
            .clamp(0.0, 1.0);

        let check_key = ElementId::NamedChild(self.id.clone().into(), "__ctx_row_chk_t".into());
        let check_sample = Presence::new(check_key, self.checked, duration_base(), EASE_FLUID)
            .exit(duration_fast(), EASE_STANDARD)
            .sample(window, cx);
        let check_t = check_sample.progress.clamp(0.0, 1.0);

        let accent_hsla: Hsla = rgb(self.kind_accent & 0x00FF_FFFF).into();
        let border_hsla: Hsla = rgb(border() & 0x00FF_FFFF).into();
        let hover_surface_hsla: Hsla = rgb(surface_hover() & 0x00FF_FFFF).into();

        // Blend row background smoothly between transparent, neutral hover,
        // and the kind-colored selected tint (with a gentle hover lift).
        let unselected_bg = Hsla {
            a: 0.72 * hover_t,
            ..hover_surface_hsla
        };
        let selected_bg = Hsla {
            a: 0.14 + 0.06 * hover_t,
            ..accent_hsla
        };
        let row_bg = lerp_hsla(unselected_bg, selected_bg, check_t);

        let box_border = lerp_hsla(border_hsla, accent_hsla, check_t);
        let box_bg = Hsla {
            a: 0.22 * check_t,
            ..accent_hsla
        };
        let badge_bg = Hsla {
            a: 0.12 + 0.10 * check_t,
            ..accent_hsla
        };
        let on_toggle = self.on_toggle;

        div()
            .id(self.id)
            .w_full()
            .min_w_0()
            .h(px(self.row_h))
            .flex_shrink_0()
            .when(self.bottom_gap > 0.0, |el| el.mb(px(self.bottom_gap)))
            .px_2()
            .rounded(RADIUS_SM)
            .bg(row_bg)
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .on_hover(move |hovered, _w, cx| {
                hover_state.update(cx, |v, _| *v = *hovered);
                cx.notify(view_id);
            })
            .when(self.interactive, |el| {
                el.on_mouse_down(MouseButton::Left, move |_e, w, cx| {
                    cx.stop_propagation();
                    on_toggle(w, cx);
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
                            .size(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(box_border)
                            .bg(box_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .when(check_sample.is_mounted(), |el| {
                                el.child(
                                    svg()
                                        .path("icons/check.svg")
                                        .size(px(6.5 + 3.5 * check_t))
                                        .opacity(check_t)
                                        .text_color(rgb(self.kind_accent)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .size(px(16.0))
                            .rounded(RADIUS_SM)
                            .bg(badge_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .flex_shrink_0()
                            .child(
                                svg()
                                    .path(if self.is_agent_blk {
                                        "icons/sparkles.svg"
                                    } else {
                                        "icons/square-terminal.svg"
                                    })
                                    .size(px(10.0))
                                    .text_color(rgb(self.kind_accent)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(text_muted()))
                            .flex_shrink_0()
                            .child(self.index_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .font_family(self.mono_family)
                            .text_size(px(11.5))
                            .text_color(rgb(text_primary()))
                            .truncate()
                            .child(self.cmd),
                    ),
            )
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(text_muted()))
                    .flex_shrink_0()
                    .child(self.meta_label),
            )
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
    active: bool,
    tooltip_text: String,
    tooltip: Option<Entity<TooltipController>>,
    on_click: Rc<dyn Fn(&mut Window, &mut App)>,
}

impl BlocksActionButton {
    fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }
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
        let active_key = ElementId::NamedChild(self.id.clone().into(), "__blocks_btn_act".into());
        let active_t = Presence::new(active_key, self.active, duration_base(), EASE_STANDARD)
            .sample(window, cx)
            .progress;

        let rest_hsla: Hsla = rgb(text_muted() & 0x00FF_FFFF).into();
        let hover_hsla: Hsla = rgb(self.hover_color & 0x00FF_FFFF).into();
        let icon_color = lerp_hsla(rest_hsla, hover_hsla, hover_t.max(active_t));
        let bg_alpha = (0.20 * active_t + 0.16 * hover_t * (1.0 - 0.5 * active_t)).clamp(0.0, 0.30);
        let bg_color = Hsla {
            a: bg_alpha,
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
) -> BlocksActionButton {
    BlocksActionButton {
        id,
        icon,
        hover_color,
        active: false,
        tooltip_text,
        tooltip,
        on_click: Rc::new(on_click),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockLine, BlockSpan, BlockStatus, VIRTUAL_LINE_CHUNK, build_line_y_offsets,
        compute_block_search_hits, compute_virtual_line_window, find_case_insensitive_ranges,
    };

    fn make_line(text: &str) -> BlockLine {
        BlockLine {
            spans: vec![BlockSpan {
                text: text.to_string(),
                fg: 0xffffff,
                bg: None,
                bold: false,
                italic: false,
                underline: false,
                hyperlink: None,
            }],
        }
    }

    #[test]
    fn find_case_insensitive_ranges_handles_nbsp_and_utf8() {
        let text = "\u{00A0}\u{00A0}Hello\u{00A0}World\n错误: hello world";
        let ranges = find_case_insensitive_ranges(text, "hello world");
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].clone()], "Hello\u{00A0}World");
        assert_eq!(&text[ranges[1].clone()], "hello world");
    }

    #[test]
    fn find_case_insensitive_ranges_matches_cjk_substrings() {
        let text = "连接成功: 主机 A\n连接失败: 主机 B";
        let ranges = find_case_insensitive_ranges(text, "主机");
        assert_eq!(ranges.len(), 2);
        assert_eq!(&text[ranges[0].clone()], "主机");
        assert_eq!(&text[ranges[1].clone()], "主机");
    }

    #[test]
    fn compute_block_search_hits_scans_all_lines_without_300_line_cap() {
        let lines: Vec<BlockLine> = (0..1200)
            .map(|i| make_line(&format!("line {i}: needle_value")))
            .collect();
        let mut engine = super::BlockEngine::new();
        engine.push_synthetic_block(
            crabport_blocks::BlockKind::Shell,
            "seq 1200".to_string(),
            "/tmp".to_string(),
            lines,
            BlockStatus::Success,
            100,
        );
        let block = &engine.blocks[0];
        let all_hits = compute_block_search_hits(std::slice::from_ref(block), "needle_value", false);
        assert_eq!(all_hits.len(), 1200);
        assert_eq!(all_hits[0].line_idx, 0);
        assert_eq!(all_hits[0].display_line_idx, 0);
        assert_eq!(all_hits[1199].line_idx, 1199);
        assert_eq!(all_hits[1199].occ_in_block, 1199);

        let filtered_hits =
            compute_block_search_hits(std::slice::from_ref(block), "needle_value", true);
        assert_eq!(filtered_hits.len(), 1200);
        assert_eq!(filtered_hits[1199].display_line_idx, 1199);
    }

    #[test]
    fn virtual_line_window_slices_large_output_and_respects_pinned_selection() {
        let owned: Vec<BlockLine> = (0..2000)
            .map(|i| make_line(&format!("row-{i:04}: some output payload")))
            .collect();
        let refs: Vec<&BlockLine> = owned.iter().collect();
        let line_h = 18.0;
        let y_offsets = build_line_y_offsets(&refs, 80, line_h);
        assert_eq!(y_offsets.len(), 2001);

        // Viewport around line 1000..1040
        let win = compute_virtual_line_window(&y_offsets, 1000.0 * line_h, 1040.0 * line_h, None);
        assert!(win.start <= 1000);
        assert!(win.end >= 1040);
        assert_eq!(win.start % VIRTUAL_LINE_CHUNK, 0);
        assert!(win.len() <= VIRTUAL_LINE_CHUNK * 4);

        // Pinned selection expands window to keep drag offsets valid
        let pinned = compute_virtual_line_window(
            &y_offsets,
            1000.0 * line_h,
            1040.0 * line_h,
            Some(960..1024),
        );
        assert!(pinned.start <= 960);
        assert!(pinned.end >= 1040);
    }

    #[core::prelude::v1::test]
    fn output_selection_drag_extracts_text_and_plain_click_clears() {
        let mut state = super::BlocksState::new();
        let text = gpui::SharedString::from("\u{00A0}\u{00A0}hello world\nsecond line");

        // Drag selection from "hello" across space to "world"
        assert!(!state.apply_output_selection(super::BlockOutputSelEvent::Begin {
            block_id: 7,
            line_range: 0..2,
            anchor: 4,
            head: 4,
            dragging: true,
            text: text.clone(),
        }));
        assert!(!state.apply_output_selection(super::BlockOutputSelEvent::Drag {
            block_id: 7,
            head: 15,
        }));
        assert!(!state.apply_output_selection(super::BlockOutputSelEvent::End { block_id: 7 }));
        assert!(state.has_output_selection());
        assert_eq!(state.selected_output_text().as_deref(), Some("hello world"));

        // Plain single click (empty drag) clears selection and requests composer refocus
        assert!(!state.apply_output_selection(super::BlockOutputSelEvent::Begin {
            block_id: 7,
            line_range: 0..2,
            anchor: 6,
            head: 6,
            dragging: true,
            text,
        }));
        assert!(state.apply_output_selection(super::BlockOutputSelEvent::End { block_id: 7 }));
        assert!(!state.has_output_selection());
    }

    #[core::prelude::v1::test]
    fn sticky_search_bar_stays_pinned_when_block_top_scrolls_above_viewport() {
        // Block spans Y = 100..2100 (header = 32px), viewport = 500px.
        // 1. Block top visible at Y=100 (scroll_top=0): rides inside block at 100 + 32 + 10 = 142.
        let y_visible = super::compute_sticky_search_top(100.0, 2100.0, 32.0, 0.0, 500.0, false);
        assert!((y_visible - 142.0).abs() < 0.01);

        // 2. Scrolled down into the middle of the block (scroll_top=900):
        //    block top is far above viewport -> pins cleanly with single-pane top spacing (14px).
        let y_scrolled = super::compute_sticky_search_top(100.0, 2100.0, 32.0, 900.0, 500.0, false);
        assert!((y_scrolled - 14.0).abs() < 0.01);

        // 3. Multi-pane mode pins comfortably below the top floating pane pill (42px).
        let y_multi = super::compute_sticky_search_top(100.0, 2100.0, 32.0, 900.0, 500.0, true);
        assert!((y_multi - 42.0).abs() < 0.01);

        // 4. Even when scrolled completely past the block, stays pinned at top so
        //    active Ctrl+F never disappears into off-screen space.
        let y_past = super::compute_sticky_search_top(100.0, 400.0, 32.0, 900.0, 500.0, false);
        assert!((y_past - 14.0).abs() < 0.01);
    }
}
