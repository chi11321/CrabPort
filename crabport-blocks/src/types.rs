//! Core Blocks mode data types shared between the engine, AI bridge, and UI.

use std::time::{Duration, Instant};

/// Message broadcast to sibling panes in the same tab when Sync Input is on
/// and Blocks mode is active (command submission & interrupts reuse
/// `write_synced_bytes` so even mixed classic/Blocks panes stay in sync).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockSyncMsg {
    /// Mirror live composer text across sibling Blocks input bars.
    Draft(String),
    /// Mirror `Clear Blocks` (`Ctrl+L` / trash button) across sibling panes.
    Clear,
}

/// Origin / execution mode of a command block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockKind {
    /// Standard shell command sent to the PTY.
    #[default]
    Shell,
    /// Direct `/agent` invocation executed inside Blocks mode.
    Agent,
}

/// Lifecycle state of a single command block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockStatus {
    Running,
    Success,
    Failed(i32),
    Done,
}

/// A contiguous run of terminal cells sharing identical ANSI styling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSpan {
    pub text: String,
    pub fg: u32,
    pub bg: Option<u32>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// Optional OSC 8 terminal hyperlink URI captured from the cell.
    pub hyperlink: Option<String>,
}

/// One ANSI-styled output line captured from the terminal grid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockLine {
    pub spans: Vec<BlockSpan>,
}

impl BlockLine {
    pub fn plain_text(&self) -> String {
        let mut s = String::new();
        for span in &self.spans {
            s.push_str(&span.text);
        }
        s
    }

    pub fn is_blank(&self) -> bool {
        self.spans.iter().all(|s| s.text.trim().is_empty())
    }
}

/// One executed command + its live or completed ANSI-colored output.
#[derive(Clone, Debug)]
pub struct CommandBlock {
    pub id: u64,
    pub kind: BlockKind,
    pub command: String,
    pub cwd: String,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
    pub status: BlockStatus,
    pub lines: Vec<BlockLine>,
    /// Monotonically incremented whenever `lines` is updated (lets UI caches
    /// like output link detection skip work on steady-state repaint frames).
    pub output_rev: u64,
    pub collapsed: bool,
    /// `true` for shell / external PTY blocks whose output is synced from the
    /// live terminal grid; `false` for synthetic blocks (e.g. inline `/agent`
    /// conversation blocks managed by their own UI session).
    pub pty_managed: bool,
    pub(crate) start_abs_line: i64,
    pub(crate) start_osc_seq: u64,
    pub(crate) last_seen_grid_rev: u64,
    pub(crate) last_output_at: Instant,
    pub(crate) last_abs_line: i64,
    pub(crate) last_cursor_plain: String,
    pub(crate) last_prompt_returned: bool,
    pub(crate) saw_output: bool,
    pub(crate) saw_alt_screen: bool,
}

impl CommandBlock {
    pub fn plain_output(&self) -> String {
        self.lines
            .iter()
            .map(BlockLine::plain_text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn duration_label(&self) -> String {
        let elapsed = self
            .finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started_at);
        format_duration_short(elapsed)
    }
}

/// Human-friendly compact duration label (`42ms`, `1.8s`, `2m15s`).
pub fn format_duration_short(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", d.as_secs_f32())
    } else {
        let secs = d.as_secs();
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

/// Preserve leading indentation and multi-space alignment (e.g. `ls -la`,
/// `git status`, JSON, CLI tables) using non-breaking spaces, while keeping
/// single spaces between normal words breakable so long lines can soft-wrap
/// inside narrow panes without inflating flex min-content width.
pub fn preserve_indent_spaces(text: &str) -> String {
    if !text.contains(' ') {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            let start = i;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            let count = i - start;
            if start == 0 || count > 1 {
                for _ in 0..count {
                    out.push('\u{00A0}');
                }
            } else {
                out.push(' ');
            }
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserve_indent_keeps_single_word_spaces_breakable() {
        assert_eq!(preserve_indent_spaces("hello world"), "hello world");
        assert_eq!(
            preserve_indent_spaces("  indented   table col"),
            "\u{00A0}\u{00A0}indented\u{00A0}\u{00A0}\u{00A0}table col"
        );
    }

    #[test]
    fn format_duration_short_ranges() {
        assert_eq!(format_duration_short(Duration::from_millis(85)), "85ms");
        assert_eq!(format_duration_short(Duration::from_millis(1450)), "1.5s");
        assert_eq!(format_duration_short(Duration::from_secs(125)), "2m5s");
    }
}
