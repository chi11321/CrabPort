//! Headless Blocks block engine (`BlockEngine`) — manages command blocks,
//! live grid capture, OSC 133 + heuristic completion detection, prompt CWD
//! extraction, and history cycling.

use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line},
    term::cell::Flags,
    vte::ansi::{Color, NamedColor},
};
use crabport_terminal::terminal::TerminalSession;

use crate::bridge::PendingExternalBlock;
use crate::prompt::{
    extract_command_after_prompt, extract_cwd_from_prompt, line_matches_echoed_command,
    row_looks_like_prompt,
};
use crate::types::{BlockKind, BlockLine, BlockSpan, BlockStatus, CommandBlock};

/// Maximum retained command blocks per terminal pane.
pub const MAX_BLOCKS: usize = 100;
/// Maximum lines captured per block (guards against runaway `yes` floods while
/// allowing full capture across the terminal scrollback buffer).
pub const MAX_LINES_PER_BLOCK: usize = 50_000;
/// Idle settle window before heuristic prompt detection marks a block complete.
const PROMPT_SETTLE_IDLE: Duration = Duration::from_millis(140);
/// Minimum elapsed time before silent commands (e.g. `cd`, `mkdir`) can settle.
const SILENT_CMD_SETTLE_MIN: Duration = Duration::from_millis(180);

/// Configurable runtime preferences passed from `crabport-core`'s `BlocksConfig`
/// into [`BlockEngine`] (keeps `crabport-blocks` free of config-file coupling).
#[derive(Clone, Copy, Debug)]
pub struct BlockEnginePrefs {
    pub max_blocks: usize,
    pub auto_collapse_previous: bool,
    pub auto_collapse_line_threshold: usize,
}

impl Default for BlockEnginePrefs {
    fn default() -> Self {
        Self {
            max_blocks: MAX_BLOCKS,
            auto_collapse_previous: false,
            auto_collapse_line_threshold: 0,
        }
    }
}

/// Pure-Rust per-pane Blocks engine state (zero GPUI dependency).
pub struct BlockEngine {
    pub blocks: Vec<CommandBlock>,
    next_block_id: u64,
    pub selected_block: Option<u64>,
    history_cursor: Option<usize>,
    history_draft: String,
    pub pending_scroll_bottom: bool,
    /// Best-effort CWD inferred from shell prompts (PowerShell, cmd.exe,
    /// SSH bash/zsh/CentOS/Starship) when OSC 7 isn't populated.
    pub detected_cwd: Option<String>,
    /// Last `grid_revision` scanned for idle prompt CWD detection so idle
    /// frames don't re-lock the terminal grid.
    last_prompt_scan_rev: u64,
    /// Monotonically bumped whenever the AI-visible block snapshot changes
    /// (add, clear, adopt, output change, status change, or selection change)
    /// so UI frames skip rebuilding `BlockAiBridge` snapshots when idle.
    pub snapshot_rev: u64,
}

impl Default for BlockEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockEngine {
    pub fn new() -> Self {
        Self {
            blocks: Vec::new(),
            next_block_id: 1,
            selected_block: None,
            history_cursor: None,
            history_draft: String::new(),
            pending_scroll_bottom: false,
            detected_cwd: None,
            last_prompt_scan_rev: u64::MAX,
            snapshot_rev: 0,
        }
    }

    pub fn bump_snapshot_rev(&mut self) {
        self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
    }

    /// True if the latest PTY-managed block is still executing.
    pub fn has_running_block(&self) -> bool {
        self.blocks
            .last()
            .is_some_and(|b| b.pty_managed && b.status == BlockStatus::Running)
    }

    /// True when a running PTY-managed block is inside its short prompt-settle / silent
    /// command window and needs another animation frame to check settle timing.
    /// Once a long-running command (e.g. `sleep 60`, `tail -f`) is quietly
    /// waiting for PTY output, this returns `false` so the UI stays at 0% idle
    /// CPU until the PTY wakeup loop signals new bytes.
    pub fn needs_settle_poll(&self) -> bool {
        let Some(block) = self.blocks.last() else {
            return false;
        };
        if !block.pty_managed || block.status != BlockStatus::Running {
            return false;
        }
        if block.last_prompt_returned || block.saw_alt_screen {
            return true;
        }
        let now = Instant::now();
        now.saturating_duration_since(block.last_output_at)
            < PROMPT_SETTLE_IDLE + Duration::from_millis(80)
            || now.saturating_duration_since(block.started_at)
                < SILENT_CMD_SETTLE_MIN + Duration::from_millis(80)
    }

    /// Append a synthetic block (used by slash commands such as inline
    /// `/agent` conversation blocks whose body is managed outside the PTY grid).
    pub fn push_synthetic_block(
        &mut self,
        kind: BlockKind,
        command: String,
        cwd: String,
        lines: Vec<BlockLine>,
        status: BlockStatus,
        max_blocks: usize,
    ) -> u64 {
        let now = Instant::now();
        let id = self.next_block_id;
        self.next_block_id = self.next_block_id.wrapping_add(1);
        self.blocks.push(CommandBlock {
            id,
            kind,
            command,
            cwd,
            started_at: now,
            finished_at: (status != BlockStatus::Running).then_some(now),
            status,
            lines,
            output_rev: 1,
            collapsed: false,
            pty_managed: false,
            start_abs_line: 0,
            start_osc_seq: 0,
            last_seen_grid_rev: 0,
            last_output_at: now,
            last_abs_line: 0,
            last_cursor_plain: String::new(),
            last_prompt_returned: false,
            saw_output: true,
            saw_alt_screen: false,
        });
        let cap = max_blocks.clamp(10, 500);
        if self.blocks.len() > cap {
            let overflow = self.blocks.len() - cap;
            self.blocks.drain(0..overflow);
        }
        self.selected_block = Some(id);
        self.pending_scroll_bottom = true;
        self.bump_snapshot_rev();
        id
    }

    /// Update the status (and completion timestamp) of a synthetic block such
    /// as an inline `/agent` session block.
    pub fn update_synthetic_block_status(&mut self, block_id: u64, status: BlockStatus) -> bool {
        let Some(block) = self
            .blocks
            .iter_mut()
            .find(|b| b.id == block_id && !b.pty_managed)
        else {
            return false;
        };
        if block.status == status {
            return false;
        }
        block.status = status;
        block.finished_at = (status != BlockStatus::Running).then(Instant::now);
        block.output_rev = block.output_rev.wrapping_add(1);
        self.bump_snapshot_rev();
        true
    }

    /// Commands executed in this session (oldest → newest), used to rank
    /// completions.
    pub fn session_commands(&self) -> Vec<String> {
        self.blocks.iter().map(|b| b.command.clone()).collect()
    }

    /// Submit a command from the Blocks composer (or a block's Re-run button).
    /// Returns the exact bytes written to the PTY so the caller can broadcast
    /// them to sibling panes when Sync Input is enabled.
    pub fn submit_command(
        &mut self,
        raw_cmd: &str,
        cwd_hint: Option<&str>,
        session: &Arc<TerminalSession>,
    ) -> Option<Vec<u8>> {
        self.submit_command_with_prefs(raw_cmd, cwd_hint, session, BlockEnginePrefs::default())
    }

    /// Submit a command honoring user Blocks preferences (`max_blocks`,
    /// `auto_collapse_previous`).
    pub fn submit_command_with_prefs(
        &mut self,
        raw_cmd: &str,
        cwd_hint: Option<&str>,
        session: &Arc<TerminalSession>,
        prefs: BlockEnginePrefs,
    ) -> Option<Vec<u8>> {
        let cmd = raw_cmd.trim();
        if cmd.is_empty() {
            return None;
        }

        // Handle `clear` / `cls` cleanly by wiping prior Blocks blocks while still
        // forwarding the command to the real PTY.
        let lower = cmd.to_ascii_lowercase();
        let is_clear = lower == "clear" || lower == "cls" || lower == "clear-host";

        // Finalize any still-running prior PTY block before launching a new one.
        let now = Instant::now();
        if let Some(prev) = self.blocks.last_mut() {
            if prev.pty_managed && prev.status == BlockStatus::Running {
                prev.status = BlockStatus::Done;
                prev.finished_at = Some(now);
            }
            if prefs.auto_collapse_previous && !is_clear {
                prev.collapsed = true;
            }
        }

        if is_clear {
            self.blocks.clear();
            self.selected_block = None;
        }

        let start_abs_line = session.monotonic_cursor_line();
        let start_osc_seq = session.osc_prompt_seq();
        let grid_rev = session.grid_revision();
        session.clear_osc_exit_code();

        let cwd = cwd_hint
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.detected_cwd.clone())
            .unwrap_or_default();

        if !is_clear {
            let id = self.next_block_id;
            self.next_block_id = self.next_block_id.wrapping_add(1);
            self.blocks.push(CommandBlock {
                id,
                kind: BlockKind::Shell,
                command: cmd.to_string(),
                cwd,
                started_at: now,
                finished_at: None,
                status: BlockStatus::Running,
                lines: Vec::new(),
                output_rev: 0,
                collapsed: false,
                pty_managed: true,
                start_abs_line,
                start_osc_seq,
                last_seen_grid_rev: grid_rev,
                last_output_at: now,
                last_abs_line: start_abs_line,
                last_cursor_plain: String::new(),
                last_prompt_returned: false,
                saw_output: false,
                saw_alt_screen: false,
            });
            let cap = prefs.max_blocks.clamp(10, 500);
            if self.blocks.len() > cap {
                let overflow = self.blocks.len() - cap;
                self.blocks.drain(0..overflow);
            }
            self.selected_block = Some(id);
            self.pending_scroll_bottom = true;
        }
        self.bump_snapshot_rev();

        self.history_cursor = None;
        self.history_draft.clear();

        // Record in CrabPort's persistent command history right away so
        // Up/Down and the History panel see Blocks commands immediately.
        session.record_history_command(cmd);

        let normalized = cmd.replace("\r\n", "\n");
        let is_multiline = normalized.contains('\n');
        let mut bytes = Vec::with_capacity(normalized.len() + 16);
        if is_multiline && session.bracketed_paste_mode() {
            bytes.extend_from_slice(b"\x1b[200~");
            bytes.extend_from_slice(normalized.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~\r");
        } else {
            bytes.extend_from_slice(normalized.as_bytes());
            bytes.push(b'\r');
        }
        session.write(&bytes);
        Some(bytes)
    }

    /// Clear all rendered Blocks blocks without killing the shell session.
    pub fn clear_blocks(&mut self) {
        self.blocks.clear();
        self.selected_block = None;
        self.bump_snapshot_rev();
    }

    /// Adopt commands queued out-of-band (e.g. from AI `terminal_run`) as live
    /// Blocks Command Blocks so AI actions appear natively in the block feed.
    pub fn adopt_external_blocks(&mut self, pending: Vec<PendingExternalBlock>) -> bool {
        if pending.is_empty() {
            return false;
        }
        let now = Instant::now();
        for ext in pending {
            let cmd = ext.command.trim();
            if cmd.is_empty() {
                continue;
            }
            let lower = cmd.to_ascii_lowercase();
            if lower == "clear" || lower == "cls" || lower == "clear-host" {
                self.blocks.clear();
                self.selected_block = None;
                continue;
            }
            if let Some(prev) = self.blocks.last_mut()
                && prev.pty_managed
                && prev.status == BlockStatus::Running
            {
                prev.status = BlockStatus::Done;
                prev.finished_at = Some(now);
            }
            let id = self.next_block_id;
            self.next_block_id = self.next_block_id.wrapping_add(1);
            let cwd = if ext.cwd.is_empty() {
                self.detected_cwd.clone().unwrap_or_default()
            } else {
                ext.cwd
            };
            self.blocks.push(CommandBlock {
                id,
                kind: BlockKind::Agent,
                command: cmd.to_string(),
                cwd,
                started_at: ext.started_at,
                finished_at: None,
                status: BlockStatus::Running,
                lines: Vec::new(),
                output_rev: 0,
                collapsed: false,
                pty_managed: true,
                start_abs_line: ext.start_abs_line,
                start_osc_seq: ext.start_osc_seq,
                last_seen_grid_rev: ext.grid_rev,
                last_output_at: ext.started_at,
                last_abs_line: ext.start_abs_line,
                last_cursor_plain: String::new(),
                last_prompt_returned: false,
                saw_output: false,
                saw_alt_screen: false,
            });
            if self.blocks.len() > MAX_BLOCKS {
                let overflow = self.blocks.len() - MAX_BLOCKS;
                self.blocks.drain(0..overflow);
            }
            self.selected_block = Some(id);
            self.pending_scroll_bottom = true;
        }
        self.bump_snapshot_rev();
        true
    }

    /// Toggle collapse/expand on a specific block by id.
    pub fn toggle_collapse(&mut self, block_id: u64) {
        if let Some(b) = self.blocks.iter_mut().find(|b| b.id == block_id) {
            b.collapsed = !b.collapsed;
        }
    }

    /// Reset history cursor after manual typing or completion acceptance.
    pub fn reset_history_cursor(&mut self) {
        self.history_cursor = None;
    }

    /// Navigate command history (`older = true` for Up, `false` for Down).
    /// Returns the new composer text to apply when navigation moved.
    pub fn navigate_history(
        &mut self,
        older: bool,
        current_input: &str,
        history: &[String],
    ) -> Option<String> {
        if history.is_empty() {
            return None;
        }
        if older {
            let next_idx = match self.history_cursor {
                None => {
                    self.history_draft = current_input.to_string();
                    0
                }
                Some(i) if i + 1 < history.len() => i + 1,
                Some(i) => i,
            };
            self.history_cursor = Some(next_idx);
            history.get(next_idx).cloned()
        } else {
            match self.history_cursor {
                None => None,
                Some(0) => {
                    self.history_cursor = None;
                    Some(std::mem::take(&mut self.history_draft))
                }
                Some(i) => {
                    let next_idx = i - 1;
                    self.history_cursor = Some(next_idx);
                    history.get(next_idx).cloned()
                }
            }
        }
    }

    /// Sync the currently running block (and fallback prompt CWD) from the
    /// live `alacritty_terminal` grid. Returns `true` if a running block still
    /// needs periodic completion polling.
    pub fn sync_from_session(
        &mut self,
        session: &Arc<TerminalSession>,
        default_bg: u32,
        prefs: BlockEnginePrefs,
        resolve_color: impl Fn(&Color) -> u32,
    ) -> bool {
        let now = Instant::now();
        let alt_screen = session.alt_screen_active();
        let grid_rev = session.grid_revision();
        let osc_seq = session.osc_prompt_seq();

        // Opportunistically detect CWD from the live prompt (and the row
        // directly above for 2-line prompts like Starship / Oh-My-Zsh) whenever
        // new output hits the terminal — works immediately on fresh SSH
        // connections before any command is run.
        if !alt_screen && grid_rev != self.last_prompt_scan_rev {
            self.last_prompt_scan_rev = grid_rev;
            if let Some((cur_line, prev_line)) = read_cursor_and_prev_line_plain(session) {
                if let Some(cwd) = extract_cwd_from_prompt(&cur_line)
                    .or_else(|| prev_line.as_deref().and_then(extract_cwd_from_prompt))
                {
                    self.detected_cwd = Some(cwd);
                }
            }
        }

        let Some(block) = self.blocks.last_mut() else {
            return false;
        };
        if !block.pty_managed || block.status != BlockStatus::Running {
            return false;
        }

        if alt_screen {
            block.saw_alt_screen = true;
            block.last_output_at = now;
            return true;
        }

        let osc_finished = osc_seq > block.start_osc_seq;

        // Fast path: when neither the terminal grid nor OSC prompt sequence
        // advanced since our last poll, skip locking and snapshotting up to
        // 2,000 grid rows — only check whether the prompt settle timer elapsed.
        if !osc_finished && !block.saw_alt_screen && grid_rev == block.last_seen_grid_rev {
            let cursor_advanced = block.last_abs_line > block.start_abs_line;
            let idle_settled = now.saturating_duration_since(block.last_output_at)
                >= PROMPT_SETTLE_IDLE
                && (block.saw_output
                    || cursor_advanced
                    || now.saturating_duration_since(block.started_at) >= SILENT_CMD_SETTLE_MIN);
            if block.last_prompt_returned && idle_settled {
                block.finished_at = Some(now);
                block.status = match session.osc_last_exit_code() {
                    Some(0) => BlockStatus::Success,
                    Some(code) => BlockStatus::Failed(code),
                    None => BlockStatus::Done,
                };
                if prefs.auto_collapse_line_threshold > 0
                    && block.lines.len() >= prefs.auto_collapse_line_threshold
                {
                    block.collapsed = true;
                }
                self.pending_scroll_bottom = true;
                self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
                return false;
            }
            return true;
        }

        // Snapshot styled lines from `start_abs_line` through the live cursor.
        let (mut captured, cursor_plain, prev_plain, current_abs) =
            snapshot_styled_block_lines(session, block.start_abs_line, default_bg, &resolve_color);

        // Strip echoed command line from the very top of captured output.
        if let Some(first) = captured.first() {
            let first_plain = first.plain_text();
            if line_matches_echoed_command(&first_plain, &block.command) {
                captured.remove(0);
            }
        }

        // Detect prompt return across single-line prompts, 2-line wrapped
        // prompts (e.g. long PowerShell `PS C:\very\long\` + `\path>`), and
        // prompts sitting one line above an empty cursor row.
        //
        // CRITICAL: Only check `prompt_on_wrapped` when `cursor_plain` is NOT
        // already a complete single-line prompt (`!prompt_on_cursor`) AND
        // `prev_plain` looks like an incomplete prompt prefix — otherwise
        // concatenating a normal 1-line command output (e.g. `/root`) onto an
        // SSH prompt (`root@box:~#`) would falsely match `prompt_on_wrapped`
        // and pop both the prompt AND the command's output!
        let cursor_advanced = current_abs > block.start_abs_line;
        let prompt_on_cursor = row_looks_like_prompt(&cursor_plain)
            && !line_matches_echoed_command(&cursor_plain, &block.command);
        let prompt_on_wrapped = !prompt_on_cursor
            && prev_plain
                .as_deref()
                .filter(|p| !p.is_empty() && !cursor_plain.is_empty() && looks_like_wrapped_prompt_head(p))
                .map(|p| format!("{p}{cursor_plain}"))
                .as_deref()
                .is_some_and(|w| {
                    row_looks_like_prompt(w) && !line_matches_echoed_command(w, &block.command)
                });
        let prompt_on_prev = !prompt_on_cursor
            && !prompt_on_wrapped
            && cursor_plain.is_empty()
            && prev_plain.as_deref().is_some_and(|p| {
                row_looks_like_prompt(p) && !line_matches_echoed_command(p, &block.command)
            });

        let prompt_returned =
            cursor_advanced && (prompt_on_cursor || prompt_on_wrapped || prompt_on_prev);
        block.last_prompt_returned = prompt_returned;

        // Strip trailing prompt row(s) and trailing blanks BEFORE comparing
        // against `block.lines`, so stable prompt frames don't look like fresh
        // output and keep resetting `last_output_at`.
        if osc_finished || prompt_returned {
            if prompt_on_wrapped && captured.len() >= 2 {
                captured.pop();
                captured.pop();
            } else if let Some(last) = captured.last()
                && row_looks_like_prompt(&last.plain_text())
            {
                captured.pop();
            } else if prompt_on_prev {
                while captured.last().is_some_and(BlockLine::is_blank) {
                    captured.pop();
                }
                if let Some(last) = captured.last()
                    && row_looks_like_prompt(&last.plain_text())
                {
                    captured.pop();
                }
            }
        }
        while captured.last().is_some_and(BlockLine::is_blank) {
            captured.pop();
        }

        // Only refresh `last_output_at` when actual visible lines, cursor row,
        // or cursor text changed — NOT when Windows ConPTY / PowerShell emits
        // silent title or cursor-blink escape frames that bump `grid_rev`.
        let lines_changed = captured.len() != block.lines.len() || captured != block.lines;
        let visible_changed = lines_changed
            || current_abs != block.last_abs_line
            || cursor_plain != block.last_cursor_plain;
        if visible_changed {
            block.last_seen_grid_rev = grid_rev;
            block.last_abs_line = current_abs;
            block.last_cursor_plain = cursor_plain;
            block.last_output_at = now;
            block.saw_output = true;
        } else if grid_rev != block.last_seen_grid_rev {
            block.last_seen_grid_rev = grid_rev;
            if cursor_advanced {
                block.saw_output = true;
            }
        }

        let idle_settled = now.saturating_duration_since(block.last_output_at) >= PROMPT_SETTLE_IDLE
            && (block.saw_output
                || cursor_advanced
                || now.saturating_duration_since(block.started_at) >= SILENT_CMD_SETTLE_MIN);

        let finished = osc_finished
            || (block.saw_alt_screen && !alt_screen && idle_settled)
            || (prompt_returned && idle_settled);

        if lines_changed {
            block.lines = captured;
            block.output_rev = block.output_rev.wrapping_add(1);
            self.pending_scroll_bottom = true;
            self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
        }

        if finished {
            block.finished_at = Some(now);
            block.status = match session.osc_last_exit_code() {
                Some(0) => BlockStatus::Success,
                Some(code) => BlockStatus::Failed(code),
                None => BlockStatus::Done,
            };
            if prefs.auto_collapse_line_threshold > 0
                && block.lines.len() >= prefs.auto_collapse_line_threshold
            {
                block.collapsed = true;
            }
            self.pending_scroll_bottom = true;
            self.snapshot_rev = self.snapshot_rev.wrapping_add(1);
            false
        } else {
            true
        }
    }
}

/// Returns `true` when `line` looks like the first wrapped half of a prompt
/// that overflowed onto the next terminal row (e.g. `PS C:\very\long\path\`
/// before its closing `>`, or `[root@host /very/long/` before its closing `]#`).
fn looks_like_wrapped_prompt_head(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || row_looks_like_prompt(t) {
        return false;
    }
    // Wrapped Windows PowerShell prompt (`PS C:\...` without `>` yet)
    if let Some(rest) = t.strip_prefix("PS ")
        && !rest.contains('>')
    {
        return true;
    }
    // Wrapped Windows cmd.exe prompt (`C:\...` without `>` yet)
    if t.len() >= 3
        && t.as_bytes()[0].is_ascii_alphabetic()
        && t.as_bytes()[1] == b':'
        && t.as_bytes()[2] == b'\\'
        && !t.contains('>')
    {
        return true;
    }
    // Wrapped bracketed SSH prompt (`[user@host /long/path` without `]`)
    if t.starts_with('[') && t.contains('@') && !t.contains(']') {
        return true;
    }
    // Wrapped `user@host:/long/path` without prompt sigil yet
    if let Some(at) = t.find('@')
        && at > 0
        && !t[..at].contains(char::is_whitespace)
        && t[at + 1..].contains(':')
    {
        return true;
    }
    false
}

fn read_grid_row_plain(
    grid: &alacritty_terminal::grid::Grid<alacritty_terminal::term::cell::Cell>,
    row_idx: Line,
) -> String {
    let line = &grid[row_idx];
    let cols = grid.columns();
    let mut out = String::with_capacity(cols);
    for c in 0..cols {
        let cell = &line[Column(c)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        out.push(cell.c);
    }
    out.trim_end().to_string()
}

fn read_cursor_and_prev_line_plain(session: &TerminalSession) -> Option<(String, Option<String>)> {
    session.try_with_term_mut(|term| {
        let grid = term.grid();
        let cur_line = grid.cursor.point.line;
        let cur = read_grid_row_plain(grid, cur_line);
        let prev = if cur_line.0 > grid.topmost_line().0 {
            Some(read_grid_row_plain(grid, Line(cur_line.0 - 1)))
        } else {
            None
        };
        (cur, prev)
    })
}

/// Inspect the live terminal grid at the cursor's logical line and extract any
/// unexecuted command typed after the shell prompt.
///
/// Handles soft-wrapped multi-row commands (`Flags::WRAPLINE`) and ignores
/// dim / muted autosuggestion ghost text painted after the cursor (such as
/// `zsh-autosuggestions`, `fish`, or PSReadLine predictions).
pub fn extract_unexecuted_prompt_command(session: &TerminalSession) -> Option<String> {
    if session.alt_screen_active() {
        return None;
    }
    let logical_line = session.with_term(|term| {
        let grid = term.grid();
        let cursor_line = grid.cursor.point.line;
        let cursor_col = grid.cursor.point.column.0;
        let topmost = grid.topmost_line().0;
        let bottommost = grid.bottommost_line().0;
        let cols = grid.columns();
        if cols == 0 {
            return String::new();
        }

        // Walk upward across wrapped lines to find the start of this logical prompt line.
        let mut start_row = cursor_line.0;
        while start_row > topmost {
            let prev = &grid[Line(start_row - 1)];
            if prev[Column(cols - 1)].flags.contains(Flags::WRAPLINE) {
                start_row -= 1;
            } else {
                break;
            }
        }

        // Walk downward across wrapped lines from `cursor_line`.
        let mut end_row = cursor_line.0;
        while end_row < bottommost {
            let row = &grid[Line(end_row)];
            if row[Column(cols - 1)].flags.contains(Flags::WRAPLINE) {
                end_row += 1;
            } else {
                break;
            }
        }

        let is_ghost_cell = |cell: &alacritty_terminal::term::cell::Cell| -> bool {
            cell.flags.contains(Flags::DIM)
                || matches!(
                    cell.fg,
                    Color::Named(NamedColor::BrightBlack | NamedColor::DimForeground)
                        | Color::Indexed(8)
                        | Color::Indexed(238..=248)
                )
        };

        let mut out = String::with_capacity(((end_row - start_row + 1) as usize) * cols);
        for r in start_row..=end_row {
            let row = &grid[Line(r)];
            let mut row_str = String::with_capacity(cols);
            for c in 0..cols {
                let cell = &row[Column(c)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                // Stop when ghost/autosuggestion text begins at or after the cursor.
                if (r > cursor_line.0 || (r == cursor_line.0 && c >= cursor_col))
                    && cell.c != ' '
                    && is_ghost_cell(cell)
                {
                    break;
                }
                row_str.push(cell.c);
            }
            if r < end_row {
                out.push_str(&row_str);
            } else {
                out.push_str(row_str.trim_end());
            }
        }
        out
    });

    extract_command_after_prompt(&logical_line)
}

fn snapshot_styled_block_lines(
    session: &TerminalSession,
    start_abs_line: i64,
    default_bg: u32,
    resolve_color: &impl Fn(&Color) -> u32,
) -> (Vec<BlockLine>, String, Option<String>, i64) {
    session.with_term(|term| {
        let grid = term.grid();
        let history_size = grid.history_size() as i64;
        let cursor_line = grid.cursor.point.line.0 as i64;
        let current_abs = history_size + cursor_line;
        let cols = grid.columns();

        // Clamp start within available scrollback and max per-block cap.
        let min_abs = (current_abs - MAX_LINES_PER_BLOCK as i64).max(0);
        let from_abs = start_abs_line.max(min_abs).min(current_abs);

        let mut lines = Vec::with_capacity((current_abs - from_abs + 1).max(0) as usize);
        let mut cursor_plain = String::new();
        let mut prev_plain: Option<String> = None;

        for abs in from_abs..=current_abs {
            let grid_row = (abs - history_size) as i32;
            if grid_row < grid.topmost_line().0 || grid_row > grid.bottommost_line().0 {
                continue;
            }
            let row = &grid[Line(grid_row)];
            let mut spans: Vec<BlockSpan> = Vec::new();
            let mut row_plain = String::new();

            for col in 0..cols {
                let cell = &row[Column(col)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let inverse = cell.flags.contains(Flags::INVERSE);
                let mut fg = resolve_color(&cell.fg);
                let custom_bg = cell.bg != Color::Named(NamedColor::Background);
                let mut bg = if custom_bg {
                    Some(resolve_color(&cell.bg))
                } else {
                    None
                };
                if inverse {
                    let old_fg = fg;
                    fg = bg.unwrap_or(default_bg);
                    bg = Some(old_fg);
                }
                let bold = cell.flags.contains(Flags::BOLD);
                let italic = cell.flags.contains(Flags::ITALIC);
                let underline = cell.flags.contains(Flags::UNDERLINE);
                let hyperlink = cell.hyperlink().map(|h| h.uri().to_string());

                let ch = cell.c;
                row_plain.push(ch);

                let can_merge = spans.last().is_some_and(|last| {
                    last.fg == fg
                        && last.bg == bg
                        && last.bold == bold
                        && last.italic == italic
                        && last.underline == underline
                        && last.hyperlink == hyperlink
                });
                if can_merge {
                    let last = spans.last_mut().unwrap();
                    last.text.push(ch);
                    if let Some(zw) = cell.zerowidth() {
                        for &zc in zw {
                            last.text.push(zc);
                            row_plain.push(zc);
                        }
                    }
                } else {
                    let mut text = String::new();
                    text.push(ch);
                    if let Some(zw) = cell.zerowidth() {
                        for &zc in zw {
                            text.push(zc);
                            row_plain.push(zc);
                        }
                    }
                    spans.push(BlockSpan {
                        text,
                        fg,
                        bg,
                        bold,
                        italic,
                        underline,
                        hyperlink,
                    });
                }
            }

            // Trim trailing default-background whitespace spans so copy/render
            // stay crisp without padding blanks.
            while let Some(last) = spans.last_mut() {
                if last.bg.is_none() {
                    let trimmed_len = last.text.trim_end_matches(' ').len();
                    last.text.truncate(trimmed_len);
                    if last.text.is_empty() {
                        spans.pop();
                        continue;
                    }
                }
                break;
            }

            if abs == current_abs {
                cursor_plain = row_plain.trim_end().to_string();
            } else if abs + 1 == current_abs {
                prev_plain = Some(row_plain.trim_end().to_string());
            }

            lines.push(BlockLine { spans });
        }

        (lines, cursor_plain, prev_plain, current_abs)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_navigation_cycles_and_restores_draft() {
        let mut engine = BlockEngine::new();
        let history = vec![
            "cargo test".to_string(),
            "git status".to_string(),
            "ls -la".to_string(),
        ];

        assert_eq!(
            engine.navigate_history(true, "draft", &history).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            engine
                .navigate_history(true, "cargo test", &history)
                .as_deref(),
            Some("git status")
        );
        assert_eq!(
            engine
                .navigate_history(false, "git status", &history)
                .as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            engine
                .navigate_history(false, "cargo test", &history)
                .as_deref(),
            Some("draft")
        );
        assert_eq!(engine.navigate_history(false, "draft", &history), None);
    }

    #[test]
    fn ssh_single_line_output_is_preserved_and_not_eaten_as_wrapped_prompt() {
        let backend = Arc::new(crabport_terminal::pty::FailedPtyBackend::new("test".into()));
        let session = Arc::new(TerminalSession::new(backend, 80, 24));
        session.feed_escape(b"root@server:~# ");

        let mut engine = BlockEngine::new();
        engine.submit_command_with_prefs(
            "pwd",
            Some("~"),
            &session,
            BlockEnginePrefs::default(),
        );

        // Simulate remote SSH echoing `pwd`, outputting `/root`, and returning prompt.
        session.feed_escape(b"pwd\r\n/root\r\nroot@server:~# ");

        let _ = engine.sync_from_session(&session, 0x000000, BlockEnginePrefs::default(), |_| {
            0xFFFFFF
        });

        let block = engine.blocks.last().expect("block exists");
        assert_eq!(block.plain_output(), "/root");
    }

    #[test]
    fn wrapped_two_line_powershell_prompt_strips_both_prompt_rows_but_keeps_output() {
        let backend = Arc::new(crabport_terminal::pty::FailedPtyBackend::new("test".into()));
        let session = Arc::new(TerminalSession::new(backend, 40, 24));
        session.feed_escape(b"PS C:\\Users\\dev> ");

        let mut engine = BlockEngine::new();
        engine.submit_command_with_prefs(
            "echo hi",
            None,
            &session,
            BlockEnginePrefs::default(),
        );

        // Simulate output `hi` followed by a 2-line wrapped PowerShell prompt.
        session.feed_escape(
            b"echo hi\r\nhi\r\nPS C:\\Users\\dev\\very\\long\\project\\dir\\sub> ",
        );

        let _ = engine.sync_from_session(&session, 0x000000, BlockEnginePrefs::default(), |_| {
            0xFFFFFF
        });

        let block = engine.blocks.last().expect("block exists");
        assert_eq!(block.plain_output(), "hi");
    }

    #[test]
    fn synthetic_agent_block_is_not_overwritten_by_pty_sync_and_updates_status() {
        let backend = Arc::new(crabport_terminal::pty::FailedPtyBackend::new("test".into()));
        let session = Arc::new(TerminalSession::new(backend, 80, 24));
        session.feed_escape(b"user@box:~$ ");

        let mut engine = BlockEngine::new();
        let id = engine.push_synthetic_block(
            BlockKind::Agent,
            "/agent check disk usage".to_string(),
            "~".to_string(),
            Vec::new(),
            BlockStatus::Running,
            MAX_BLOCKS,
        );
        assert!(!engine.has_running_block());
        assert!(!engine.needs_settle_poll());

        session.feed_escape(b"some unrelated terminal output\r\n");
        let keep_polling =
            engine.sync_from_session(&session, 0x000000, BlockEnginePrefs::default(), |_| {
                0xFFFFFF
            });
        assert!(!keep_polling);
        assert_eq!(engine.blocks.last().unwrap().status, BlockStatus::Running);
        assert!(engine.blocks.last().unwrap().lines.is_empty());

        assert!(engine.update_synthetic_block_status(id, BlockStatus::Success));
        assert_eq!(engine.blocks.last().unwrap().status, BlockStatus::Success);
        assert!(engine.blocks.last().unwrap().finished_at.is_some());
    }
}
