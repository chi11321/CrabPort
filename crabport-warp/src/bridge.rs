//! Thread-safe bridge between a pane's [`crate::engine::WarpEngine`] and
//! `crabport-agent` so AI `terminal_read` receives structured command blocks
//! and AI `terminal_run` materializes live Warp blocks on screen.

use std::time::Instant;

use crate::types::{WarpBlock, WarpBlockStatus};

/// Compact, cx-free summary of one Warp block shared with the AI agent so
/// `terminal_read` receives structured command/status/output blocks instead of
/// raw scrollback noise.
#[derive(Clone, Debug)]
pub struct WarpBlockAiSummary {
    pub id: u64,
    pub command: String,
    pub cwd: String,
    pub status: WarpBlockStatus,
    pub duration: String,
    pub output: String,
    pub selected: bool,
}

/// Command injected into the PTY out-of-band (e.g. by the AI agent's
/// `terminal_run` tool) that should materialize as a live Warp Command Block
/// on the next frame.
#[derive(Clone, Debug)]
pub struct PendingExternalWarpBlock {
    pub command: String,
    pub cwd: String,
    pub start_abs_line: i64,
    pub start_osc_seq: u64,
    pub grid_rev: u64,
    pub started_at: Instant,
}

#[derive(Default)]
struct WarpAiBridgeInner {
    blocks: Vec<WarpBlockAiSummary>,
    pending_external: Vec<PendingExternalWarpBlock>,
}

/// Cx-free shared bridge between a pane's [`crate::engine::WarpEngine`] and
/// the AI agent's terminal handles.
#[derive(Default)]
pub struct WarpAiBridge {
    inner: parking_lot::Mutex<WarpAiBridgeInner>,
}

impl WarpAiBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Refresh the AI-readable snapshot of the pane's current Warp blocks.
    pub fn sync_snapshot(&self, blocks: &[WarpBlock], selected_block: Option<u64>) {
        let summaries: Vec<WarpBlockAiSummary> = blocks
            .iter()
            .map(|b| WarpBlockAiSummary {
                id: b.id,
                command: b.command.clone(),
                cwd: b.cwd.clone(),
                status: b.status,
                duration: b.duration_label(),
                output: b.plain_output(),
                selected: selected_block == Some(b.id),
            })
            .collect();
        self.inner.lock().blocks = summaries;
    }

    /// Queue a command executed via `terminal_run` so the pane adopts it as a
    /// live Warp Command Block on the next frame.
    pub fn queue_external_command(
        &self,
        command: String,
        cwd: String,
        start_abs_line: i64,
        start_osc_seq: u64,
        grid_rev: u64,
    ) {
        self.inner
            .lock()
            .pending_external
            .push(PendingExternalWarpBlock {
                command,
                cwd,
                start_abs_line,
                start_osc_seq,
                grid_rev,
                started_at: Instant::now(),
            });
    }

    /// Drain any externally queued commands for adoption into the engine.
    pub fn take_external_commands(&self) -> Vec<PendingExternalWarpBlock> {
        std::mem::take(&mut self.inner.lock().pending_external)
    }

    /// Format recent Warp blocks into a structured, low-noise transcript for
    /// the AI agent's `terminal_read` tool, capped to approximately `max_lines`.
    /// Returns `None` when no Warp blocks exist yet so the caller falls back
    /// to raw `session.dump_text`.
    pub fn format_blocks_for_ai(&self, max_lines: usize) -> Option<String> {
        let guard = self.inner.lock();
        if guard.blocks.is_empty() {
            return None;
        }
        let max_lines = max_lines.clamp(1, 2000);
        let mut rendered_blocks: Vec<String> = Vec::new();
        let mut used_lines = 0usize;

        for b in guard.blocks.iter().rev() {
            let status_str = match b.status {
                WarpBlockStatus::Running => "running".to_string(),
                WarpBlockStatus::Success => "exit 0".to_string(),
                WarpBlockStatus::Failed(code) => format!("exit {code}"),
                WarpBlockStatus::Done => "done".to_string(),
            };
            let mut meta = vec![format!("Block #{}", b.id)];
            if b.selected {
                meta.push("selected".to_string());
            }
            if !b.cwd.is_empty() {
                meta.push(format!("cwd: {}", b.cwd));
            }
            meta.push(status_str);
            meta.push(b.duration.clone());

            let header = format!("=== {} ===\n$ {}", meta.join(" | "), b.command);
            let out_lines: Vec<&str> = if b.output.is_empty() {
                Vec::new()
            } else {
                b.output.lines().collect()
            };

            let block_cost = 2 + out_lines.len().max(1);
            if used_lines > 0 && used_lines + block_cost > max_lines {
                break;
            }
            let body = if out_lines.is_empty() {
                "(no output)".to_string()
            } else {
                let remaining = max_lines.saturating_sub(used_lines + 2).max(1);
                if out_lines.len() > remaining {
                    let skip = out_lines.len() - remaining;
                    format!(
                        "... ({skip} earlier lines omitted)\n{}",
                        out_lines[skip..].join("\n")
                    )
                } else {
                    out_lines.join("\n")
                }
            };
            used_lines += block_cost;
            rendered_blocks.push(format!("{header}\n{body}"));
        }

        rendered_blocks.reverse();
        Some(rendered_blocks.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::WarpEngine;
    use crate::types::{WarpLine, WarpSpan};

    #[test]
    fn bridge_formats_structured_blocks_and_adopts_external() {
        let bridge = WarpAiBridge::new();
        assert_eq!(bridge.format_blocks_for_ai(50), None);

        bridge.queue_external_command("uname -a".to_string(), "/root".to_string(), 10, 2, 7);
        let pending = bridge.take_external_commands();
        assert_eq!(pending.len(), 1);

        let mut engine = WarpEngine::new();
        assert!(engine.adopt_external_blocks(pending));
        assert_eq!(engine.blocks.len(), 1);
        engine.blocks[0].status = WarpBlockStatus::Success;
        engine.blocks[0].lines = vec![WarpLine {
            spans: vec![WarpSpan {
                text: "Linux host 6.8.0".to_string(),
                fg: 0xffffff,
                bg: None,
                bold: false,
                italic: false,
                underline: false,
            }],
        }];
        bridge.sync_snapshot(&engine.blocks, engine.selected_block);

        let formatted = bridge.format_blocks_for_ai(50).expect("formatted blocks");
        assert!(formatted.contains("Block #1"));
        assert!(formatted.contains("selected"));
        assert!(formatted.contains("cwd: /root"));
        assert!(formatted.contains("exit 0"));
        assert!(formatted.contains("$ uname -a"));
        assert!(formatted.contains("Linux host 6.8.0"));
    }
}
