//! AI assistant panel — chat with the configured provider.
//!
//! Sibling of [`super::sftp::SftpPanel`] / [`super::history_command_panel`]:
//! renders inside the right-hand panel strip's "AI" tab (see
//! `crabport-ui/src/layouts/panel.rs`). Visible whenever AI is enabled in
//! settings (`config.ai.enabled`), independent of the terminal backend.
//!
//! Layout (top → bottom): scrollable message list, inline error line, a
//! multi-line input area sitting directly on the panel background, and a
//! bottom row holding the combined provider·model picker (one searchable
//! dropdown listing every configured provider's models) plus a stop button
//! while a reply streams. Assistant turns show a reasoning model's
//! chain-of-thought as a dimmed block above the answer.
//!
//! Streaming model: [`AiPanel::send`] spawns a [`ChatStream`] (which runs
//! its HTTP work on its own worker thread) and pumps [`StreamEvent`]s into
//! the message list via `cx.spawn`; the Stop button cancels through a
//! `ChatStream` clone — clones share the same channels. A `generation`
//! counter drops late events from superseded streams.
//!
//! The agent itself — the system prompt, the tool specs and every tool
//! implementation (captured/visible execution, local file reads, HTTP fetch,
//! tunnel lifecycle, SFTP), plus the compaction rules — lives in
//! `crabport-agent`. This panel adds the streaming pump, the approval cards,
//! and [`UiAgentSession`]: the cx-free adapter that hands the agent a snapshot
//! of this pane's terminal (the crate cannot depend on GPUI, so the UI
//! implements its `AgentSession` trait).
//!
//! Model lists: fetched per provider from each endpoint's `/models` API
//! (via [`crabport_ai::OpenAiProvider::list_models`], offloaded to a
//! background thread with `smol::unblock`), auto-fetched once per endpoint
//! (editing an endpoint's URL produces a new key and re-fetches).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use async_broadcast::Receiver;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::{InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{Sizable as _, Size};
use crabport_core::t;

use crabport_agent::limits::EXEC_CAPTURE_TIMEOUT;
use crabport_agent::{
    Agent, AgentSession, COMPACTED_HEADER, COMPACTION_PROMPT, CompactCall, CompactTurn, Executed,
    RegistryTunnel, TerminalDescriptor, ToolKind, ToolOutcome, ToolTable, TurnRole, agent_tools,
    compaction_cut, compaction_transcript, system_prompt_with_terminals,
};
use crabport_ai::{
    AiError, ChatMessage, ChatRequest, ChatResponse, ChatStream, StreamEvent, ToolCall,
};
use crabport_core::config::{self, ToolPermission};
use crabport_sftp::FileEntry;
use crabport_ssh::TunnelManager;
use crabport_terminal::terminal::{BackendEvent, ExecCallback, ExecCancel};
use gpui_component::ActiveTheme as _;
use gpui_component::text::{TextView, TextViewStyle};

use crate::ai;
use crate::color::*;
use crate::components::button::Button;
use crate::components::dropdown::Dropdown;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::preset::reveal::Reveal;
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_MD, RADIUS_SM, duration_fast, duration_moderate,
};
use crate::views::terminal::{AgentTerminalHandles, TerminalView};
use crate::views::tunnels::TunnelRegistry;

/// The user's decision on one tool call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolDecision {
    /// Waiting for the user; the turn does not continue until it is resolved.
    Pending,
    Allowed,
    Denied,
    /// The call cannot run on this connection — resolved without a click
    /// (e.g. captured execution on a backend with a single byte stream).
    /// The result explains why, and the loop continues so the model can
    /// retry with a tool that works.
    Unavailable,
}

/// The card's title for one tool.
pub(crate) fn tool_title(name: &str) -> String {
    match name {
        "terminal_list" => t!("ai_panel.tool_terminal_list_title").to_string(),
        "terminal_read" => t!("ai_panel.tool_read_title").to_string(),
        "terminal_exec" | "terminal_run" => t!("ai_panel.tool_exec_title").to_string(),
        "fetch" => t!("ai_panel.tool_fetch_title").to_string(),
        "read_file" => t!("ai_panel.tool_read_file_title").to_string(),
        "read_directory" => t!("ai_panel.tool_read_dir_title").to_string(),
        "tunnel_create" => t!("ai_panel.tool_tunnel_create_title").to_string(),
        "tunnel_open" => t!("ai_panel.tool_tunnel_open_title").to_string(),
        "tunnel_close" => t!("ai_panel.tool_tunnel_close_title").to_string(),
        "tunnel_delete" => t!("ai_panel.tool_tunnel_delete_title").to_string(),
        "tunnel_list" => t!("ai_panel.tool_tunnel_list_title").to_string(),
        "sftp_list" => t!("ai_panel.tool_sftp_list_title").to_string(),
        "sftp_download" => t!("ai_panel.tool_sftp_download_title").to_string(),
        "sftp_upload" => t!("ai_panel.tool_sftp_upload_title").to_string(),
        other => t!("ai_panel.tool_unknown", name = other).to_string(),
    }
}

/// Semantic icon for each agent tool (replaces the old universal sparkles icon).
pub(crate) fn tool_icon(name: &str) -> &'static str {
    match name {
        "terminal_list" | "terminal_read" | "terminal_exec" | "terminal_run" => {
            "icons/square-terminal.svg"
        }
        "read_file" => "icons/file.svg",
        "read_directory" | "sftp_list" => "icons/folder.svg",
        "sftp_download" => "icons/download.svg",
        "sftp_upload" => "icons/upload.svg",
        "fetch" => "icons/monitor-cloud.svg",
        "tunnel_create" | "tunnel_open" | "tunnel_close" | "tunnel_delete" | "tunnel_list" => {
            "icons/waypoints.svg"
        }
        _ => "icons/square-terminal.svg",
    }
}

/// One tool call the assistant asked for, together with its decision and —
/// once allowed — its result. Lives on the [`DisplayMessage`] that requested
/// it, so the conversation list can render the approval card and the wire
/// history can replay the call and its result.
#[derive(Clone)]
pub(crate) struct ToolCallState {
    pub(crate) call: ToolCall,
    /// Parsed `call.arguments`; `None` when the model sent invalid JSON (the
    /// card then shows the raw text and approving executes nothing).
    pub(crate) args: Option<serde_json::Value>,
    pub(crate) decision: ToolDecision,
    /// Result text: tool output, or why it was refused. `None` while the call
    /// is still running (or still waiting for a decision).
    pub(crate) result: Option<String>,
    /// Native table the card renders instead of the code fence, when the
    /// result is an enumerable list (tunnel list, directory listing). The
    /// same cells went to the model as `text` in JSON.
    pub(crate) table: Option<ToolTable>,
    /// True between approving an execution and its output settling — the card
    /// shows a running state and the loop waits instead of continuing.
    pub(crate) running: bool,
    /// Exit status of a captured (`terminal_exec`) command, when one was
    /// reported. `None` for reads, visible runs, and commands whose status
    /// never arrived.
    pub(crate) exit_code: Option<u32>,
    /// True when a captured command outlived its deadline; the card says so
    /// and the model is told the output was cut short.
    pub(crate) timed_out: bool,
    /// Token that stops the running execution — the card's stop button
    /// flips it. A fresh token per call, harmless once the call is done.
    pub(crate) cancel: ExecCancel,
    /// Whether the card shows its body (fields, result) or folds to just the
    /// header line, like the thinking section. Ignored while the card needs
    /// attention (pending approval, running) — those always stay expanded.
    pub(crate) expanded: bool,
    /// When execution started; feeds the card's elapsed readout while the
    /// call runs. `None` for a call that never got to run (refused, denied).
    pub(crate) started_at: Option<Instant>,
    /// How long the run took, once it settled — shown on the card when the
    /// wait was nontrivial. `None` for refusals, denials and instant results.
    pub(crate) ran_for: Option<Duration>,
    /// True when the user stopped this call while it was running.
    pub(crate) cancelled: bool,
}

impl ToolCallState {
    /// Human-readable view of the card's arguments, falling back to the raw
    /// JSON text when the model sent malformed arguments.
    pub(crate) fn arg_str(&self, key: &str) -> Option<&str> {
        match self.args.as_ref()?.get(key)?.as_str() {
            Some(value) => Some(value),
            None => None,
        }
    }

    pub(crate) fn arg_u64(&self, key: &str) -> Option<u64> {
        self.args.as_ref()?.get(key)?.as_u64()
    }

    /// The result as the model sees it. An exit status or the timeout
    /// marker is prefixed so even an empty output carries the outcome —
    /// "it ran and printed nothing" and "it never finished" must not look
    /// the same.
    pub(crate) fn result_for_model(&self) -> String {
        let body = self.result.clone().unwrap_or_default();
        if self.cancelled {
            let note = match ToolKind::of(&self.call.name) {
                ToolKind::ExecCapture => "[stopped by the user; output so far]",
                _ => "[stopped waiting; the operation may still be running in the background]",
            };
            return format!("{note}\n{body}");
        }
        if self.timed_out {
            return format!("[timed out; output so far]\n{body}");
        }
        match self.exit_code {
            Some(code) => format!("[exit code: {code}]\n{body}"),
            None => body,
        }
    }
}

/// Body text size for the conversation (user bubbles, assistant answers and
/// the live streaming tail), in px. Deliberately below the app default
/// (16px — gpui-component's `Theme::font_size`) so the panel reads as a
/// compact chat sidebar instead of a document. Markdown headings and code
/// blocks are scaled from this too.
pub(crate) const CONVERSATION_TEXT_SIZE: f32 = 13.0;

/// Context window assumed when the endpoint's `/models` response doesn't
/// advertise one. Most current endpoints are at least this large, and
/// compacting a little early is much better than overflowing the window.
pub(crate) const FALLBACK_CONTEXT_WINDOW: usize = 128 * 1024;

/// Share of the window at which the next request triggers compaction
/// (automatic, before the request is sent).
pub(crate) const COMPACT_AT: f32 = 0.75;

/// Share of the window kept verbatim as the recent tail after compaction —
/// the summary replaces everything older.
pub(crate) const COMPACT_KEEP: f32 = 0.4;

/// Terminal tab an AI panel is bound to.
///
/// One panel instance exists per terminal tab (see `CrabportApp::ai_panels`),
/// so a single conversation spans all split panes inside that tab — the agent
/// can list every open terminal and target any pane via `terminal`. The app
/// handle is weak so a closed window never leaks `CrabportApp`.
#[derive(Clone)]
pub struct AiSession {
    /// Tab id this AI panel belongs to.
    pub tab_id: u64,
    /// Weak handle to `CrabportApp` used to snapshot all split panes belonging
    /// to `tab_id` whenever a turn or tool call runs.
    pub app: WeakEntity<crate::app::CrabportApp>,
    /// The app's tunnel registry — lets `tunnel_list` also report the
    /// tunnels the Tunnels page started *borrowing this terminal's*
    /// connection.
    pub tunnels: Arc<TunnelRegistry>,
    /// Where registry-tunnel mutations go: the UI thread drains it and calls
    /// the app's own start/stop/delete machinery, so the store and the
    /// Tunnels page stay consistent.
    pub registry_commands: async_channel::Sender<RegistryCommand>,
}

/// A Tunnels-page mutation an agent tool asked for.
///
/// The registry itself is context-free, but starting / stopping / deleting a
/// config goes through [`crate::app::CrabportApp`]'s methods, which own the
/// store and notify the Tunnels page; the panel drains these on the UI
/// thread and calls the app there.
#[derive(Clone, Copy, Debug)]
pub enum RegistryCommand {
    /// Start `config_id`, borrowing the terminal pane `tab_id`'s connection.
    Open { config_id: i64, tab_id: u64 },
    /// Stop a running config (owned or borrowed).
    Close(i64),
    /// Delete a config, stopping it first when it runs.
    Delete(i64),
}

/// Per-pane cx-free handles + tunnel manager bundled inside [`UiAgentSession`].
#[derive(Clone)]
pub(crate) struct PaneSnapshot {
    pub(crate) handles: AgentTerminalHandles,
    pub(crate) manager: Option<Arc<TunnelManager>>,
}

/// The UI side of the agent's session boundary: the active pane's shared
/// handles PLUS every peer pane in the same tab, as the agent's tools see
/// them.
#[derive(Clone)]
pub(crate) struct UiAgentSession {
    tab_id: u64,
    active: PaneSnapshot,
    peers: Vec<(TerminalDescriptor, PaneSnapshot)>,
    /// The app's tunnel registry, read live (cx-free) so `tunnel_list` and
    /// the `t…` handlers see the current state, not the panel's last render.
    registry: Arc<TunnelRegistry>,
    /// Where registry mutations are sent; the panel's drain task owns the
    /// receiving end.
    commands: async_channel::Sender<RegistryCommand>,
    /// When `true` (inline Blocks `/agent` blocks), `write_raw` does not queue
    /// separate sibling shell blocks in the Blocks feed because the command
    /// and its output already live inside the `/agent` block's own tool card.
    suppress_external_blocks: bool,
}

impl UiAgentSession {
    pub(crate) fn new(
        tab_id: u64,
        active: PaneSnapshot,
        peers: Vec<(TerminalDescriptor, PaneSnapshot)>,
        registry: Arc<TunnelRegistry>,
        commands: async_channel::Sender<RegistryCommand>,
    ) -> Self {
        Self {
            tab_id,
            active,
            peers,
            registry,
            commands,
            suppress_external_blocks: false,
        }
    }

    pub(crate) fn new_inline(
        tab_id: u64,
        active: PaneSnapshot,
        peers: Vec<(TerminalDescriptor, PaneSnapshot)>,
        registry: Arc<TunnelRegistry>,
        commands: async_channel::Sender<RegistryCommand>,
    ) -> Self {
        Self {
            tab_id,
            active,
            peers,
            registry,
            commands,
            suppress_external_blocks: true,
        }
    }
}

impl AgentSession for UiAgentSession {
    fn allow_exec_capture(&self) -> bool {
        self.active.handles.session.allow_exec_capture()
    }

    fn allow_sftp(&self) -> bool {
        self.active.handles.session.allow_sftp()
    }

    fn allow_tunnels(&self) -> bool {
        self.active.manager.is_some()
    }

    fn cwd(&self) -> Option<String> {
        self.active.handles.cwd.clone()
    }

    fn host_id(&self) -> Option<i64> {
        self.active.handles.host_id
    }

    fn dump_text(&self, lines: usize) -> String {
        self.active.handles.session.dump_text(lines)
    }

    fn dump_command_blocks(&self, lines: usize) -> Option<String> {
        let blocks_on = config::with(|cfg| cfg.appearance.terminal.block_mode);
        if !blocks_on || self.active.handles.session.alt_screen_active() {
            return None;
        }
        self.active.handles.blocks_bridge.format_blocks_for_ai(lines)
    }

    fn try_dump_text(&self, lines: usize) -> Option<String> {
        self.active.handles.session.try_dump_text(lines)
    }

    fn grid_revision(&self) -> Option<u64> {
        Some(self.active.handles.session.grid_revision())
    }

    fn write_raw(&self, data: &[u8]) {
        let blocks_on = config::with(|cfg| cfg.appearance.terminal.block_mode);
        if blocks_on
            && !self.suppress_external_blocks
            && !self.active.handles.session.alt_screen_active()
            && (data.ends_with(b"\r") || data.ends_with(b"\n"))
            && let Ok(text) = std::str::from_utf8(data)
        {
            let cmd = text.trim_end_matches(['\r', '\n']);
            if !cmd.trim().is_empty() {
                let session = &self.active.handles.session;
                self.active.handles.blocks_bridge.queue_external_command(
                    cmd.to_string(),
                    self.active.handles.cwd.clone().unwrap_or_default(),
                    session.monotonic_cursor_line(),
                    session.osc_prompt_seq(),
                    session.grid_revision(),
                );
                self.active
                    .handles
                    .needs_repaint
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        self.active.handles.session.write_raw(data);
    }

    fn exec_capture(
        &self,
        command: &str,
        timeout: Duration,
        cancel: ExecCancel,
        done: ExecCallback,
    ) {
        self.active
            .handles
            .backend
            .exec_capture(command, timeout, cancel, done);
    }

    fn subscribe_events(&self) -> Option<Receiver<BackendEvent>> {
        Some(self.active.handles.session.subscribe_backend())
    }

    fn sftp_listing(&self) -> Option<(String, Arc<Vec<FileEntry>>)> {
        let cwd = self.active.handles.session.sftp_cwd()?;
        let entries = self.active.handles.session.sftp_entries()?;
        Some((cwd.as_str().to_string(), entries))
    }

    fn sftp_navigate(&self, path: &str) {
        self.active.handles.session.sftp_navigate(path);
    }

    fn sftp_download(&self, remote_path: &str, local_path: &str) {
        self.active
            .handles
            .session
            .sftp_download(remote_path, local_path);
    }

    fn sftp_upload(&self, local_path: &str, remote_path: &str) {
        self.active
            .handles
            .session
            .sftp_upload(local_path, remote_path);
    }

    fn tunnel_manager(&self) -> Option<Arc<TunnelManager>> {
        self.active.manager.clone()
    }

    fn registry_tunnels(&self) -> Vec<RegistryTunnel> {
        let Some(host_id) = self.active.handles.host_id else {
            return Vec::new();
        };
        self.registry
            .list()
            .into_iter()
            .filter(|view| view.host_id == host_id)
            .map(|view| RegistryTunnel {
                id: view.id,
                name: view.name,
                kind: view.kind,
                bind_addr: view.bind_addr,
                bind_port: view.bind_port,
                target_host: view.target_host,
                target_port: view.target_port,
                running: view.running,
                borrowed: view.borrowed_tab_id.is_some(),
            })
            .collect()
    }

    fn registry_is_running(&self, config_id: i64) -> bool {
        self.registry.is_running(config_id)
    }

    fn registry_live(&self, config_id: i64) -> Option<(String, u16, String, u16)> {
        let manager = self.registry.manager_for(config_id)?;
        let info = manager.list().into_iter().next()?;
        Some((
            info.bind_addr,
            info.bind_port,
            info.target_host,
            info.target_port,
        ))
    }

    fn registry_open(&self, config_id: i64) {
        let _ = self.commands.try_send(RegistryCommand::Open {
            config_id,
            tab_id: self.tab_id,
        });
    }

    fn registry_close(&self, config_id: i64) {
        let _ = self.commands.try_send(RegistryCommand::Close(config_id));
    }

    fn registry_delete(&self, config_id: i64) {
        let _ = self.commands.try_send(RegistryCommand::Delete(config_id));
    }

    fn list_terminals(&self) -> Vec<TerminalDescriptor> {
        self.peers.iter().map(|(d, _)| d.clone()).collect()
    }

    fn target_session(&self, target: Option<&str>) -> Result<Option<Arc<dyn AgentSession>>, String> {
        let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let normalized_id = raw
            .strip_prefix("pane-")
            .or_else(|| raw.strip_prefix('#'))
            .unwrap_or(raw);

        // 1. Exact pane id match.
        if let Some((_, snap)) = self.peers.iter().find(|(d, _)| d.id == normalized_id) {
            return Ok(Some(Arc::new(UiAgentSession {
                tab_id: self.tab_id,
                active: snap.clone(),
                peers: self.peers.clone(),
                registry: self.registry.clone(),
                commands: self.commands.clone(),
                suppress_external_blocks: self.suppress_external_blocks,
            })));
        }

        // 2. Case-insensitive exact label match (unambiguous).
        let exact_labels: Vec<&(TerminalDescriptor, PaneSnapshot)> = self
            .peers
            .iter()
            .filter(|(d, _)| d.label.eq_ignore_ascii_case(raw))
            .collect();
        if exact_labels.len() == 1 {
            return Ok(Some(Arc::new(UiAgentSession {
                tab_id: self.tab_id,
                active: exact_labels[0].1.clone(),
                peers: self.peers.clone(),
                registry: self.registry.clone(),
                commands: self.commands.clone(),
                suppress_external_blocks: self.suppress_external_blocks,
            })));
        }

        // 3. Case-insensitive substring label match (must be unique).
        let needle = raw.to_ascii_lowercase();
        let substr_matches: Vec<&(TerminalDescriptor, PaneSnapshot)> = self
            .peers
            .iter()
            .filter(|(d, _)| d.label.to_ascii_lowercase().contains(&needle))
            .collect();
        if substr_matches.len() == 1 {
            return Ok(Some(Arc::new(UiAgentSession {
                tab_id: self.tab_id,
                active: substr_matches[0].1.clone(),
                peers: self.peers.clone(),
                registry: self.registry.clone(),
                commands: self.commands.clone(),
                suppress_external_blocks: self.suppress_external_blocks,
            })));
        }

        let roster: String = self
            .peers
            .iter()
            .map(|(d, _)| format!("#{} ({})", d.id, d.label))
            .collect::<Vec<_>>()
            .join(", ");
        if substr_matches.len() > 1 || exact_labels.len() > 1 {
            Err(format!(
                "Ambiguous terminal '{raw}'. Specify an exact pane id from: {roster}"
            ))
        } else {
            Err(format!(
                "Unknown terminal '{raw}'. Available terminals in this window: {roster}"
            ))
        }
    }
}

/// Interaction mode of [`AiPanel`]'s bottom composer:
/// - [`Self::Agent`]: full tool suite enabled (terminal inspection, command
///   execution with approval, SFTP, tunnels).
/// - [`Self::Ask`]: read-only answer mode — no tool calls are attached to the
///   model request, so the assistant answers directly without running commands.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum AiPanelMode {
    #[default]
    Agent,
    Ask,
}

/// One entry in the combined provider·model picker.
#[derive(Clone)]
struct ComboItem {
    provider_id: String,
    model: String,
}

/// Committed display role.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayRole {
    User,
    Assistant,
    /// One summary turn standing in for everything older that was compacted
    /// away (see [`COMPACTED_HEADER`]). Replayed to the model as a user
    /// message so every OpenAI-compatible gateway accepts it.
    Summary,
}

/// One committed chat turn for display. `reasoning` (reasoning models'
/// chain-of-thought) is display-only and never sent back in follow-up
/// requests, which is why the panel keeps its own shape instead of reusing
/// the wire `ChatMessage`. `reasoning_expanded` drives the thinking
/// section's disclosure (collapsed by default once a turn completes; the
/// live streaming tail always shows it expanded).
struct DisplayMessage {
    role: DisplayRole,
    /// Refcounted so the per-frame list snapshot clones a pointer, not the
    /// text: the conversation is rebuilt for the virtual list on every
    /// render, and a streaming turn notifies ~60 times a second.
    content: SharedString,
    reasoning: SharedString,
    reasoning_expanded: bool,
    /// Tool calls this turn asked for. Empty for plain turns; the assistant
    /// message is only sent back to the model with its calls and results
    /// once every call has been resolved by the user.
    ///
    /// `Rc` for the same reason as `content`: tool results can be large
    /// (a command's captured output), and they are cloned into the list
    /// snapshot on every frame. Mutation goes through `Rc::make_mut` in
    /// [`AiPanel::tool_state_mut`], so the copy-on-write only happens when a
    /// card actually changes.
    tool_calls: Vec<Rc<ToolCallState>>,
}

/// One in-flight compaction round.
struct CompactionPlan {
    /// Index of the first message to keep verbatim; `0..cut` become the
    /// summary.
    cut: usize,
    /// The summarization stream — cancelling it (the composer's stop
    /// button) skips compaction and lets the held-up turn run as-is.
    stream: ChatStream,
}

/// AI assistant panel view.
pub struct AiPanel {
    /// Committed turns, oldest first (the system prompt is prepended at
    /// request time, not stored).
    messages: Vec<DisplayMessage>,
    /// Live assistant text streaming in right now.
    stream_buf: String,
    /// Chain-of-thought streaming in right now (reasoning models).
    stream_reasoning: String,
    /// State for the virtualized message list (gpui's `List`): only items
    /// inside the viewport are rendered each frame. Stick-to-bottom is
    /// derived from the last item's rendered bounds — gpui 0.2.2's
    /// `ListState` predates the follow-mode API Zed's vendored gpui has.
    list_state: ListState,
    /// In-flight stream. The pump task owns a clone; this handle is what
    /// the Stop button cancels through.
    stream: Option<ChatStream>,
    /// Bumped on every send; late events from an older stream are dropped.
    generation: u64,
    /// Lazily-created message input area. Auto-grow: starts at 3 visible
    /// rows, expands with the draft up to 6 (then scrolls internally).
    input: Option<Entity<TextareaState>>,
    /// Lazily-created search box for the combined picker.
    combo_search: Option<Entity<InputState>>,
    /// Set by `send`, consumed by the next `set_state` (which has a
    /// `Window`) to clear the input box.
    pending_clear: bool,
    /// Whether the message input is empty — the send button stays disabled
    /// until it isn't. Cached rather than recomputed per frame: the
    /// library's `value()` copies the whole draft, and this only changes on
    /// [`InputEvent::Change`].
    input_empty: bool,
    /// Inline error line (not-configured, API errors, fetch failures).
    error: Option<String>,
    /// Model ids per provider entry id, fetched from `{base}/models`
    /// (memory only).
    models_by_provider: HashMap<String, Vec<String>>,
    /// `"{provider_id}|{base_url}"` keys already fetched (or attempted), so
    /// each endpoint is fetched exactly once per session — editing the URL
    /// produces a new key and re-fetches.
    fetch_attempts: HashSet<String>,
    /// Number of model-list fetches in flight (drives the picker's
    /// "fetching" placeholder).
    fetching_count: usize,
    /// Combined picker open flag.
    combo_open: bool,
    /// Target host/pane selector popover open flag (when 2+ split panes exist).
    host_picker_open: bool,
    /// Active composer interaction mode (`Agent` vs read-only `Ask`).
    mode: AiPanelMode,
    /// Tracks which mode's placeholder is currently applied to `self.input`.
    placeholder_mode: AiPanelMode,
    /// Local files/directories attached via the paperclip picker or pasted
    /// from Finder/Explorer, rendered via the shared [`AttachedFilesState`].
    attached_files: AttachedFilesState,
    /// Session id for this conversation, sent as `x-opencode-session` to
    /// gateways that route by session (OpenCode's Zen / Go endpoints reject
    /// chat requests without one). Generated once per panel — the panel
    /// holds a single conversation, and the id only has to be stable across
    /// that conversation's requests.
    session_id: String,
    /// The terminal this panel (and its agent) belongs to.
    session: AiSession,
    /// This panel's agent: the tools' own state (the session-local tunnels
    /// it defined, with their never-reused ids). The terminal it acts on is
    /// supplied per call as a cx-free snapshot, so a reconnect or split
    /// cannot leave the agent holding a stale session.
    agent: Agent,
    /// Per-pane tunnel managers for agent-created tunnels, keyed by pane id
    /// so every SSH pane in this tab can host its own temporary tunnels.
    tunnel_managers: HashMap<u64, Arc<TunnelManager>>,
    /// Latest snapshotted roster of terminals in this tab, injected into the
    /// system prompt whenever 2+ panes are open.
    cached_terminals: Vec<TerminalDescriptor>,
    /// Reserved hook for turning pasted clipboard images into local file paths
    /// that the AI agent can inspect.
    image_paste_resolver: Option<crate::clipboard::ImagePastePathResolver>,
    /// Context windows learned from the endpoints' `/models` responses,
    /// keyed `"{provider_id}|{model}"`. A missing entry falls back to
    /// [`FALLBACK_CONTEXT_WINDOW`].
    model_windows: HashMap<String, usize>,
    /// Cached token estimate for the next request, shown in the composer's
    /// context chip. Recomputed when the conversation changes — building it
    /// walks the whole history, so it is deliberately not per-frame work.
    context_used: usize,
    /// In-flight compaction round, if any. Non-`None` means "busy": the
    /// held-up turn starts as soon as the summary lands.
    compaction: Option<CompactionPlan>,
    /// Transient status line above the composer (currently only
    /// "compacting"), cleared when the round ends.
    status: Option<String>,
    /// Set when the conversation was rewritten from the top (compaction):
    /// the next render, after re-splicing the row count, scrolls to the end
    /// so the user lands on the new content — scrolling at the moment of the
    /// rewrite would be a no-op, the list still holds the old row count.
    scroll_to_end_pending: bool,
    /// Received-but-not-yet-revealed content / reasoning: the reveal ticker
    /// types these out into `stream_buf` / `stream_reasoning`. Endpoints
    /// deliver tokens in bursts (sometimes one big chunk), and dumping a
    /// burst into the tail all at once is the "it just pops in" feel this
    /// layer avoids.
    stream_pending: String,
    stream_pending_reasoning: String,
    /// Character counts of the two buffers above, maintained incrementally.
    /// `reveal_step` runs ~60×/s and needs the pending length to pace the
    /// reveal; recounting it with `chars().count()` each tick would be O(n)
    /// over a buffer that can hold a whole burst of tokens.
    stream_pending_chars: usize,
    stream_pending_reasoning_chars: usize,
    /// A finished turn whose reveal is still draining; `(generation,
    /// result)`. The markdown commit waits for the drain so the final swap
    /// doesn't flash a wall of text.
    finish_pending: Option<(u64, Result<ChatResponse, AiError>)>,
    /// One reveal ticker at a time (same pattern as the elapsed ticker).
    reveal_ticking: bool,
    /// Messages typed while the assistant was busy (streaming, compacting
    /// or awaiting tool decisions), oldest first. Drained one per idle
    /// break — when a reply finishes, the head goes out on its own. The tail
    /// (last entry) is the only one the user can edit; any entry can be
    /// deleted; pressing Enter on an empty input while a message is queued
    /// cancels what is in flight and sends the head immediately.
    queue: Vec<String>,
}

impl AiPanel {
    /// Build the panel for one terminal session.
    pub fn new(session: AiSession) -> Self {
        Self {
            messages: Vec::new(),
            stream_buf: String::new(),
            stream_reasoning: String::new(),
            list_state: ListState::new(0, ListAlignment::Top, px(1000.)),
            stream: None,
            generation: 0,
            input: None,
            combo_search: None,
            pending_clear: false,
            input_empty: true,
            error: None,
            models_by_provider: HashMap::new(),
            fetch_attempts: HashSet::new(),
            fetching_count: 0,
            combo_open: false,
            host_picker_open: false,
            mode: AiPanelMode::Agent,
            placeholder_mode: AiPanelMode::Agent,
            attached_files: AttachedFilesState::default(),
            session_id: new_session_id(),
            session,
            agent: Agent::new(),
            tunnel_managers: HashMap::new(),
            cached_terminals: Vec::new(),
            image_paste_resolver: None,
            model_windows: HashMap::new(),
            context_used: 0,
            compaction: None,
            status: None,
            scroll_to_end_pending: false,
            stream_pending: String::new(),
            stream_pending_reasoning: String::new(),
            stream_pending_chars: 0,
            stream_pending_reasoning_chars: 0,
            finish_pending: None,
            reveal_ticking: false,
            queue: Vec::new(),
        }
    }

    /// The terminal this panel belongs to.
    pub fn session(&self) -> &AiSession {
        &self.session
    }

    /// Called by the content layout every render.
    pub fn set_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_input(window, cx);
        self.ensure_combo_search(window, cx);

        if self.pending_clear {
            if let Some(input) = self.input.clone() {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            }
            self.pending_clear = false;
        }
        if self.placeholder_mode != self.mode {
            self.placeholder_mode = self.mode;
            let next_ph = match self.mode {
                AiPanelMode::Agent => t!("ai_panel.placeholder").to_string(),
                AiPanelMode::Ask => t!("ai_panel.placeholder_ask").to_string(),
            };
            if let Some(input) = self.input.clone() {
                input.update(cx, |state, cx| {
                    state.set_placeholder(next_ph, window, cx);
                });
            }
        }

        // Auto-fetch each provider's model list once per endpoint so the
        // picker has options without a manual refresh. Scheduled via
        // `defer_in` — this runs inside the app's render pass, and spawning
        // network work must not happen there.
        //
        // Borrowed rather than snapshotted: this is per-frame work, and
        // `config::snapshot()` clones every provider entry.
        let mut to_fetch: Vec<String> = Vec::new();
        crabport_core::config::with(|cfg| {
            for entry in &cfg.ai.providers {
                if entry.base_url.trim().is_empty() {
                    continue;
                }
                let key = format!("{}|{}", entry.id, entry.base_url);
                if self.fetch_attempts.insert(key) {
                    to_fetch.push(entry.id.clone());
                }
            }
        });
        if !to_fetch.is_empty() {
            cx.defer_in(window, move |panel, _w, cx| {
                for provider_id in to_fetch {
                    panel.fetch_models(provider_id, cx);
                }
            });
        }
    }

    /// Release window-bound input entities before the macOS main window closes
    /// to the Dock, keeping only the conversation history and any live stream.
    pub fn prepare_for_background(&mut self) {
        self.input = None;
        self.combo_search = None;
        self.combo_open = false;
        self.input_empty = true;
    }

    /// Rebind this parked AI panel to a freshly created `CrabportApp` instance
    /// after reopening the macOS window from background.
    pub fn rebind_app(
        &mut self,
        app: WeakEntity<crate::app::CrabportApp>,
        registry_commands: async_channel::Sender<RegistryCommand>,
    ) {
        self.session.app = app;
        self.session.registry_commands = registry_commands;
    }

    /// Install a resolver that converts pasted clipboard images into local file
    /// paths so the AI agent can inspect pasted screenshots/images.
    pub fn set_image_paste_resolver(
        &mut self,
        resolver: Option<crate::clipboard::ImagePastePathResolver>,
    ) {
        self.image_paste_resolver = resolver;
    }

    fn ensure_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.is_some() {
            return;
        }
        let state = cx.new(|cx| {
            // The placeholder is the library's own: it is laid out and painted
            // with the text (same origin and font), so it lines up with the
            // caret instead of sitting under it, and it disappears the moment
            // the box holds anything — including IME composition text, which
            // lands in the editor's text while it is being composed. Keep it
            // short: the library never wraps a placeholder.
            TextareaState::new(window, cx)
                .auto_grow(2, 8)
                .submit_on_enter(true)
                .placeholder(t!("ai_panel.placeholder").to_string())
        });
        cx.subscribe(&state, |this, input, event: &InputEvent, cx| {
            match event {
                // Plain Enter sends; Shift+Enter inserts a newline without
                // submitting; Cmd/Ctrl+Enter (`secondary`) also avoids send.
                InputEvent::PressEnter { secondary, shift } => {
                    if !*secondary && !*shift {
                        this.submit(cx);
                    }
                }
                // Keep the emptiness cache in step: it drives the send
                // button's disabled state, and this is the only place the
                // draft can change (typing, paste, IME composition,
                // programmatic clears).
                InputEvent::Change => {
                    this.input_empty = input.read(cx).value().trim().is_empty();
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        self.input = Some(state);
    }

    /// A plain Enter in the input area. The editor inserts the newline
    /// *before* emitting `PressEnter`, so Enter on a box with nothing to
    /// send would leave that newline sitting there. With messages queued,
    /// the bare Enter instead means "stop what is running, send the queue"
    /// (see [`Self::send_queued_cancel_run`]).
    fn add_attached_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.attached_files.add(paths) {
            cx.notify();
        }
    }

    fn remove_attached_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        if self.attached_files.remove(path) {
            cx.notify();
        }
    }

    fn take_submission_text(&mut self, draft: &str) -> String {
        self.attached_files.take_as_markdown(draft)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let draft_empty = self
            .input
            .as_ref()
            .map(|state| state.read(cx).value().trim().is_empty())
            .unwrap_or(true);
        let empty = draft_empty && self.attached_files.is_empty();
        if empty {
            if self.queue.is_empty() {
                self.pending_clear = true;
                cx.notify();
            } else {
                self.send_queued_cancel_run(cx);
            }
            return;
        }
        // The agent is busy working (streaming, compacting, or waiting on
        // tools): the draft joins the queue instead of interrupting anything,
        // and goes out on its own once the panel is idle again.
        if self.is_busy() {
            let draft = self
                .input
                .as_ref()
                .map(|state| state.read(cx).value().to_string())
                .unwrap_or_default();
            let text = self.take_submission_text(&draft);
            if !text.is_empty() {
                self.queue.push(text);
                self.pending_clear = true;
                cx.notify();
            }
            return;
        }
        self.send(cx);
    }

    /// Whether the agent is mid-task: streaming, compacting, or waiting for
    /// a tool's approval or result — the states into which a fresh send
    /// either queues or is refused.
    fn is_busy(&self) -> bool {
        self.stream.is_some()
            || self.finish_pending.is_some()
            || self.compaction.is_some()
            || self.pending_tool_calls() > 0
    }

    fn ensure_combo_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.combo_search.is_some() {
            return;
        }
        self.combo_search = Some(cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("ai_panel.search_models").to_string())
        }));
    }

    /// Send the current input text. No-op while a reply streams or a
    /// compaction round is in flight.
    fn send(&mut self, cx: &mut Context<Self>) {
        if self.stream.is_some() || self.compaction.is_some() {
            return;
        }
        let Some(input) = self.input.clone() else {
            return;
        };
        let draft = input.read(cx).value().to_string();
        if draft.trim().is_empty() && self.attached_files.is_empty() {
            return;
        }
        // A turn that asked for tools is not over until every call has been
        // approved or refused: the wire history can't carry an unanswered
        // call, so hold the draft instead of sending a broken request.
        if self.pending_tool_calls() > 0 {
            self.error = Some(t!("ai_panel.tools_pending").to_string());
            cx.notify();
            return;
        }
        if ai::resolve_provider_session(cx, &self.session_id).is_none() {
            self.error = Some(t!("ai_panel.not_configured").to_string());
            cx.notify();
            return;
        }
        let text = self.take_submission_text(&draft);
        // Commit the user turn for display (and history) before building
        // the wire request, so it is included exactly once. Sending always
        // lands the view on the newest content — their message and the reply
        // streaming in under it — even if they had scrolled up to read.
        self.commit_and_send(text, cx);

        self.pending_clear = true;
    }

    /// Commit a user turn and start the turn for it — the identical path the
    /// first send and every queued hand-off walk, compaction included.
    /// A send always lands the view on the newest content (the user's own
    /// message), even if they had scrolled up to read.
    fn commit_and_send(&mut self, text: String, cx: &mut Context<Self>) {
        self.messages.push(DisplayMessage {
            role: DisplayRole::User,
            content: text.into(),
            reasoning: SharedString::default(),
            reasoning_expanded: false,
            tool_calls: Vec::new(),
        });
        // Deferred to render (see `settle_tool`): the new row's height is
        // measured next layout; scrolling now would land just short.
        self.scroll_to_end_pending = true;
        // Compacts first when the request would be too large, then sends.
        self.continue_after_tools(cx);
    }

    /// Send one queued message when the panel is idle again — the normal
    /// hand-off after a reply (or a turn's tool chain) completes. One at a
    /// time: the next goes out when the reply to this one finishes.
    fn send_queued(&mut self, cx: &mut Context<Self>) {
        if self.queue.is_empty() || self.is_busy() {
            return;
        }
        let text = self.queue.remove(0);
        self.commit_and_send(text, cx);
        cx.notify();
    }

    /// Enter on an empty input while messages are queued: cancel everything
    /// in flight — the reply stream, a compaction, and every running or
    /// still-unapproved tool call — then send the queue head immediately.
    /// The queue keeps its remaining entries; they go out one per turn as
    /// usual.
    fn send_queued_cancel_run(&mut self, cx: &mut Context<Self>) {
        if self.queue.is_empty() {
            return;
        }
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
        if let Some(plan) = &self.compaction {
            plan.stream.cancel();
        }
        // The cancelled pieces finalize through generation-guarded updates
        // that get dropped once the new turn starts; close them out in the
        // panel state here so the send below is not blocked.
        self.stream = None;
        self.compaction = None;
        self.status = None;
        self.stream_pending.clear();
        self.stream_pending_reasoning.clear();
        self.stream_pending_chars = 0;
        self.stream_pending_reasoning_chars = 0;
        self.finish_pending = None;
        self.generation += 1;
        // Every unresolved tool call is skipped: running ones record
        // "stopped waiting" (what the card's stop button does), unapproved
        // ones are refused with a note — the wire history can only carry
        // calls with resolved results.
        for msg_index in 0..self.messages.len() {
            for call_index in 0..self.messages[msg_index].tool_calls.len() {
                let Some(state) = self.tool_state_mut(msg_index, call_index) else {
                    continue;
                };
                let changed = state.running
                    || (state.decision == ToolDecision::Pending && state.result.is_none());
                if state.running {
                    state.cancel.cancel();
                    state.cancelled = true;
                    state.table = None;
                    state.result = Some(t!("ai_panel.tool_wait_stopped").to_string());
                    state.running = false;
                    state.ran_for = state.started_at.map(|started| started.elapsed());
                } else if state.decision == ToolDecision::Pending && state.result.is_none() {
                    state.decision = ToolDecision::Denied;
                    state.result = Some(t!("ai_panel.tool_cancelled_by_run").to_string());
                }
                if changed {
                    // The card's look changed (buttons or loader gone);
                    // let the list re-measure it.
                    let row = self.list_row_of_tool_call(msg_index, call_index);
                    if row < self.list_state.item_count() {
                        self.list_state.splice(row..row + 1, 1);
                    }
                }
            }
        }
        self.refresh_context_used();
        let text = self.queue.remove(0);
        self.commit_and_send(text, cx);
        cx.notify();
    }

    /// Put a queued entry back into the input for editing; only the queue's
    /// tail offers this (the entries go out head-first, so the tail is the
    /// one still waiting). The entry leaves the queue while edited; a
    /// re-submit while busy re-queues it.
    fn edit_queued(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.queue.len() {
            return;
        }
        let text = self.queue.remove(index);
        if let Some(input) = self.input.clone()
            && !text.is_empty()
        {
            input.update(cx, |state, cx| state.set_value(text.clone(), window, cx));
            input.update(cx, |state, cx| state.focus(window, cx));
            self.input_empty = text.trim().is_empty();
        }
        cx.notify();
    }

    /// Spawn the worker for one request and pump its events into the panel.
    ///
    /// Shared by the first turn ([`Self::send`]) and every follow-up turn the
    /// agent loop starts after tools ran ([`Self::continue_after_tools`]) —
    /// both want the same streaming tail, cancellation and generation guard.
    fn start_stream(
        &mut self,
        provider: crabport_ai::OpenAiProvider,
        request: ChatRequest,
        cx: &mut Context<Self>,
    ) {
        let stream = crabport_ai::spawn_chat_stream(Arc::new(provider), request);
        self.generation += 1;
        let generation = self.generation;
        self.stream = Some(stream.clone());
        self.stream_buf.clear();
        self.stream_reasoning.clear();
        self.stream_pending.clear();
        self.stream_pending_reasoning.clear();
        self.stream_pending_chars = 0;
        self.stream_pending_reasoning_chars = 0;
        self.finish_pending = None;
        self.error = None;
        // The "responding" row appears now; when the user was already pinned
        // to the bottom, keep them there. The scroll must wait for render's
        // splice (the row count only changes there) — `scroll_to_end_pending`
        // is exactly that deferred scroll. It only ever *sets* the flag: a
        // send just forced it, and clearing it here would undo the "sending
        // always follows the message" rule for a scrolled-up user.
        if self.is_list_at_bottom() {
            self.scroll_to_end_pending = true;
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            while let Some(event) = stream.next_event().await {
                let _ = this.update(cx, |panel, cx| {
                    if panel.generation != generation {
                        return;
                    }
                    // Buffer the chunk; the reveal ticker types it into the
                    // visible tail at a smooth pace (stick-to-bottom happens
                    // per reveal step, in `reveal_step`).
                    match event {
                        StreamEvent::Content(chunk) => {
                            panel.stream_pending_chars += chunk.chars().count();
                            panel.stream_pending.push_str(&chunk);
                        }
                        StreamEvent::Reasoning(chunk) => {
                            panel.stream_pending_reasoning_chars += chunk.chars().count();
                            panel.stream_pending_reasoning.push_str(&chunk);
                        }
                        _ => return,
                    }
                    panel.ensure_reveal_ticker(cx);
                });
            }
            let outcome = stream.result().await;
            let _ = this.update(cx, |panel, cx| {
                if panel.generation == generation {
                    panel.finish_turn(outcome, cx);
                }
            });
        })
        .detach();
    }

    /// Called from the Stop button: closes the stream's channels; the pump
    /// task observes it and finishes the turn with `Cancelled`. A compaction
    /// in flight is cancelled too — the held-up turn then runs without it.
    fn stop(&mut self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
        if let Some(plan) = &self.compaction {
            plan.stream.cancel();
        }
    }

    /// The stream ended: commit the turn — after the reveal has drained
    /// whatever is still buffered, so a burst that arrived in one final
    /// chunk still types out instead of popping in whole. Cancellation
    /// finalizes at once: the user asked it to stop, and anything not yet
    /// revealed is dropped (it never appeared on screen).
    fn finish_turn(&mut self, outcome: Result<ChatResponse, AiError>, cx: &mut Context<Self>) {
        if matches!(outcome, Err(AiError::Cancelled)) {
            self.stream_pending.clear();
            self.stream_pending_reasoning.clear();
            self.stream_pending_chars = 0;
            self.stream_pending_reasoning_chars = 0;
            self.finalize_turn(outcome, cx);
            return;
        }
        if self.stream_pending.is_empty() && self.stream_pending_reasoning.is_empty() {
            self.finalize_turn(outcome, cx);
        } else {
            self.finish_pending = Some((self.generation, outcome));
            self.ensure_reveal_ticker(cx);
        }
    }

    /// One tick of the reveal: type out buffered content (faster when the
    /// backlog is large — catching up beats literal typing). Returns whether
    /// the ticker should keep running.
    fn reveal_step(&mut self, cx: &mut Context<Self>) -> bool {
        fn reveal_into(
            pending: &mut String,
            pending_chars: &mut usize,
            shown: &mut String,
        ) -> bool {
            if pending.is_empty() {
                return false;
            }
            // The length comes from the maintained counter, not a recount:
            // this runs every tick, and the pending buffer holds whatever the
            // endpoint delivered since the last one.
            let steps = (*pending_chars / 6).clamp(3, 240);
            let split = pending
                .char_indices()
                .nth(steps)
                .map(|(index, _)| index)
                .unwrap_or(pending.len());
            let head: String = pending.drain(..split).collect();
            *pending_chars = pending_chars.saturating_sub(head.chars().count());
            shown.push_str(&head);
            true
        }

        // Pin first (reads the last rendered frame), then grow the tail.
        let stick = self.is_list_at_bottom();
        let moved = reveal_into(
            &mut self.stream_pending,
            &mut self.stream_pending_chars,
            &mut self.stream_buf,
        ) | reveal_into(
            &mut self.stream_pending_reasoning,
            &mut self.stream_pending_reasoning_chars,
            &mut self.stream_reasoning,
        );
        if moved {
            if stick {
                self.scroll_to_end_pending = true;
            }
            cx.notify();
        }
        let draining = !self.stream_pending.is_empty() || !self.stream_pending_reasoning.is_empty();
        if draining {
            return true;
        }
        // Drained: commit the finished turn, if one is waiting.
        if let Some((generation, outcome)) = self.finish_pending.take()
            && self.generation == generation
        {
            self.finalize_turn(outcome, cx);
        }
        false
    }

    /// Start the reveal ticker unless one is running. The task stops itself
    /// once both buffers are drained (and after committing a waiting turn).
    fn ensure_reveal_ticker(&mut self, cx: &mut Context<Self>) {
        if self.reveal_ticking {
            return;
        }
        self.reveal_ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                smol::Timer::after(Duration::from_millis(16)).await;
                let keep = this
                    .update(cx, |panel, cx| panel.reveal_step(cx))
                    .unwrap_or(false);
                if !keep {
                    let _ = this.update(cx, |panel, _cx| panel.reveal_ticking = false);
                    return;
                }
            }
        })
        .detach();
    }

    /// Commit the finished turn (the reveal has drained or was cancelled).
    fn finalize_turn(&mut self, outcome: Result<ChatResponse, AiError>, cx: &mut Context<Self>) {
        self.stream = None;
        let partial = std::mem::take(&mut self.stream_buf);
        let partial_reasoning = std::mem::take(&mut self.stream_reasoning);
        match outcome {
            Ok(response) => {
                let calls = response.message.tool_calls.clone();
                let text = if response.message.content.trim().is_empty() {
                    partial
                } else {
                    response.message.content
                };
                let reasoning = if response.reasoning.trim().is_empty() {
                    partial_reasoning
                } else {
                    response.reasoning
                };
                self.push_partial(text, reasoning, Vec::new());
                // Tool calls requested by this turn are attached now — the
                // card rows are what the user approves before anything runs.
                if !calls.is_empty() {
                    self.push_tool_calls(calls, cx);
                }
            }
            Err(AiError::Cancelled) => {
                // Keep whatever streamed in before the stop.
                self.push_partial(partial, partial_reasoning, Vec::new());
            }
            Err(err) => {
                self.push_partial(partial, partial_reasoning, Vec::new());
                self.error = Some(err.to_string());
            }
        }
        // The turn changed the history; keep the context chip honest.
        self.refresh_context_used();
        cx.notify();
        // The panel is idle again (unless tool calls just opened): hand off
        // the queue head now, or leave it for the next idle break.
        self.send_queued(cx);
    }

    /// Attach the tool calls from one assistant turn to the conversation.
    ///
    /// The assistant's own text (if any) is already committed by
    /// [`Self::push_partial`]; when the model answered with *only* tool calls
    /// that leaves nothing to show, so this pushes an empty assistant turn to
    /// carry the calls — the card is the turn.
    fn push_tool_calls(&mut self, calls: Vec<ToolCall>, cx: &mut Context<Self>) {
        // A call that cannot run on this terminal is refused right here,
        // without a click: nothing would happen on approval, and the model is
        // better off hearing "use a tool that works" immediately so it can
        // retry while the user watches (terminal_run on a Serial connection,
        // the tunnel/SFTP tools on a local terminal, …).
        let session = self.agent_session(cx);
        let blocked = |name: &str, args: Option<&serde_json::Value>| -> Option<String> {
            let Some(session) = session.as_ref() else {
                return Some(t!("ai_panel.tool_terminal_closed").to_string());
            };
            self.agent
                .blocked_reason_for_args(session.as_ref(), name, args)
        };

        let mut auto_resolved = false;
        let states: Vec<Rc<ToolCallState>> = calls
            .into_iter()
            .map(|call| {
                let args = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
                let mut state = ToolCallState {
                    call,
                    args,
                    decision: ToolDecision::Pending,
                    result: None,
                    table: None,
                    running: false,
                    exit_code: None,
                    timed_out: false,
                    cancel: ExecCancel::default(),
                    started_at: None,
                    ran_for: None,
                    expanded: true,
                    cancelled: false,
                };
                if let Some(reason) = blocked(&state.call.name, state.args.as_ref()) {
                    state.decision = ToolDecision::Unavailable;
                    state.result = Some(reason);
                    auto_resolved = true;
                }
                Rc::new(state)
            })
            .collect();

        let attach_to_last = self
            .messages
            .last()
            .is_some_and(|msg| msg.role == DisplayRole::Assistant && msg.tool_calls.is_empty());
        if attach_to_last {
            self.messages.last_mut().unwrap().tool_calls = states;
        } else {
            self.messages.push(DisplayMessage {
                role: DisplayRole::Assistant,
                content: SharedString::default(),
                reasoning: SharedString::default(),
                reasoning_expanded: false,
                tool_calls: states,
            });
        }
        // The last row grew (or a new one appeared); make sure the list
        // re-measures it, and bring it into view when the user is at the
        // bottom — there is something to approve. Scrolled-up readers keep
        // their place. Deferred to render (see `settle_tool`), so the scroll
        // lands after the new card rows are measured.
        let stick = self.is_list_at_bottom();
        self.remeasure_row(self.list_row_of_message(self.messages.len() - 1));
        if stick {
            self.scroll_to_end_pending = true;
        }

        // Calls the Agent settings already decided: `Allow` runs them now,
        // `Deny` refuses them now, both without a click — the card still
        // records what happened, and the loop continues once every call of
        // the turn has a result. `Confirm` (the default, and anything not
        // configured) leaves the card waiting for the user.
        let msg_index = self.messages.len() - 1;
        let agent_cfg = config::snapshot().ai.agent;
        let preset: Vec<(usize, ToolPermission)> = self.messages[msg_index]
            .tool_calls
            .iter()
            .enumerate()
            .filter(|(_, state)| state.decision == ToolDecision::Pending)
            .map(|(call_ix, state)| (call_ix, agent_cfg.permission(&state.call.name)))
            .filter(|(_, permission)| *permission != ToolPermission::Confirm)
            .collect();
        for (call_ix, permission) in preset {
            auto_resolved = true;
            match permission {
                ToolPermission::Allow => self.run_tool(msg_index, call_ix, cx),
                _ => self.settle_tool_result(
                    msg_index,
                    call_ix,
                    t!("ai_panel.tool_denied_policy").to_string(),
                    ToolDecision::Denied,
                    cx,
                ),
            }
        }

        cx.notify();
        // Some calls were answered without the user: let the model react to
        // the refusal instead of waiting for a click nobody needs to make.
        if auto_resolved {
            self.maybe_continue_after_tools(cx);
        }
    }

    /// Tool calls the loop is still waiting on: awaiting the user's decision,
    /// or executing with its output not settled yet. The panel refuses to
    /// send while any of these exist, and the agent loop only continues once
    /// there are none.
    fn pending_tool_calls(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|msg| msg.tool_calls.iter())
            .filter(|call| call.decision == ToolDecision::Pending || call.running)
            .count()
    }

    /// The request history: the system prompt, every committed turn, and —
    /// for assistant turns that asked for tools — the calls plus their
    /// results, which is the shape OpenAI-compatible servers require (a
    /// `tool` message must answer the `tool_calls` of the message before it).
    ///
    /// A [`DisplayRole::Summary`] turn (automatic compaction) is sent as one
    /// user message carrying the summarized history, so every
    /// OpenAI-compatible gateway accepts it.
    ///
    /// Turns with unresolved calls are skipped entirely: they cannot be
    /// replayed, and [`Self::send`] refuses to build a request while any call
    /// is pending.
    fn wire_history(&self) -> Vec<ChatMessage> {
        let mut wire: Vec<ChatMessage> = Vec::with_capacity(self.messages.len() + 1);
        let mut sys_prompt = system_prompt_with_terminals(&self.cached_terminals);
        if self.mode == AiPanelMode::Ask {
            sys_prompt.push_str(
                "\n\nYou are currently in Ask mode (read-only chat). Answer the user's question directly without attempting or claiming to execute commands or tools.",
            );
        }
        wire.push(ChatMessage::system(sys_prompt));
        for msg in &self.messages {
            match msg.role {
                DisplayRole::User => wire.push(ChatMessage::user(msg.content.to_string())),
                DisplayRole::Summary => wire.push(ChatMessage::user(format!(
                    "{COMPACTED_HEADER}{}",
                    msg.content
                ))),
                DisplayRole::Assistant => {
                    if msg.tool_calls.iter().any(|c| c.result.is_none()) {
                        continue;
                    }
                    let mut assistant = ChatMessage::assistant(msg.content.to_string());
                    assistant.tool_calls = msg.tool_calls.iter().map(|c| c.call.clone()).collect();
                    wire.push(assistant);
                    for call in &msg.tool_calls {
                        wire.push(ChatMessage::tool_result(
                            call.call.id.clone(),
                            call.call.name.clone(),
                            call.result_for_model(),
                        ));
                    }
                }
            }
        }
        wire
    }

    /// Record the user's decision for one call and, once every call of the
    /// turn is resolved, send the results back to the model — that is what
    /// keeps the agent loop going, and it is why an approval is never a
    /// silent no-op.
    fn resolve_tool(
        &mut self,
        msg_index: usize,
        call_index: usize,
        allow: bool,
        always_allow: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.tool_state_mut(msg_index, call_index) else {
            return;
        };
        if state.decision != ToolDecision::Pending {
            return;
        }
        let tool_name = state.call.name.clone();
        // The model's arguments were unparseable: nothing may run, and it must
        // be told that instead of assuming success.
        if state.args.is_none() {
            self.settle_tool_result(
                msg_index,
                call_index,
                t!("ai_panel.tool_bad_args").to_string(),
                ToolDecision::Denied,
                cx,
            );
            return;
        }
        if !allow {
            self.settle_tool_result(
                msg_index,
                call_index,
                t!("ai_panel.tool_denied").to_string(),
                ToolDecision::Denied,
                cx,
            );
            return;
        }

        if always_allow {
            let _ = config::update(|cfg| {
                cfg.ai
                    .agent
                    .set_permission(&tool_name, ToolPermission::Allow);
            });
            let sibling_indices: Vec<usize> = self
                .messages
                .get(msg_index)
                .map(|m| {
                    m.tool_calls
                        .iter()
                        .enumerate()
                        .filter(|(ix, c)| {
                            *ix != call_index
                                && c.decision == ToolDecision::Pending
                                && c.call.name == tool_name
                        })
                        .map(|(ix, _)| ix)
                        .collect()
                })
                .unwrap_or_default();
            self.run_tool(msg_index, call_index, cx);
            for sib in sibling_indices {
                self.run_tool(msg_index, sib, cx);
            }
            return;
        }

        self.run_tool(msg_index, call_index, cx);
    }

    /// Run one approved call through the agent and settle its card with the
    /// outcome.
    ///
    /// The agent owns the work — including the polling loops, which is why it
    /// can live off the UI thread at all. It answers either a finished result
    /// ([`Executed::Done`]), a running one on a channel this side awaits
    /// ([`Executed::Pending`]), or a refusal when the call cannot start
    /// ([`Executed::Refused`]: missing arguments at execution time, or a
    /// capability the session turned out not to have).
    fn run_tool(&mut self, msg_index: usize, call_index: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_index, call_index) else {
            return;
        };
        let name = state.call.name.clone();
        let Some(args) = state.args.clone() else {
            self.settle_tool_result(
                msg_index,
                call_index,
                t!("ai_panel.tool_bad_args").to_string(),
                ToolDecision::Denied,
                cx,
            );
            return;
        };
        let Some(session) = self.agent_session(cx) else {
            self.settle_tool_result(
                msg_index,
                call_index,
                t!("ai_panel.tool_terminal_closed").to_string(),
                ToolDecision::Allowed,
                cx,
            );
            return;
        };
        // The card's elapsed readout starts with the run (also applies to
        // synchronously-completing calls, so long waits like `tunnel_list`'s
        // network work read honestly).
        if let Some(state) = self.tool_state_mut(msg_index, call_index) {
            state.started_at = Some(Instant::now());
        }
        match self.agent.run(&session, &name, &args) {
            Executed::Done(outcome) => self.finish_tool(msg_index, call_index, outcome, cx),
            Executed::Refused(reason) => {
                self.settle_tool_result(msg_index, call_index, reason, ToolDecision::Denied, cx)
            }
            Executed::Pending { outcome, cancel } => {
                if let Some(state) = self.tool_state_mut(msg_index, call_index) {
                    state.decision = ToolDecision::Allowed;
                    state.running = true;
                    state.cancel = cancel;
                }
                // The card is shrinking from buttons to a running state;
                // keep the view pinned when it was at the bottom (the same
                // rule `settle_tool` applies when the result lands).
                let stick = self.is_list_at_bottom();
                self.remeasure_row(self.list_row_of_tool_call(msg_index, call_index));
                if stick {
                    self.scroll_to_end_pending = true;
                }
                cx.notify();
                // The card now shows a running state with an elapsed readout
                // that has to tick.
                self.spawn_elapsed_ticker(cx);
                let entity = cx.entity().downgrade();
                cx.spawn(async move |_this, cx| {
                    // The agent sends exactly once; a closed channel without
                    // an outcome means its worker went away mid-call.
                    let outcome = outcome.recv().await.unwrap_or_else(|_| {
                        ToolOutcome::text(t!("ai_panel.tool_exec_capture_failed").to_string())
                    });
                    let _ = entity.update(cx, |panel, cx| {
                        panel.finish_tool(msg_index, call_index, outcome, cx);
                    });
                })
                .detach();
            }
        }
    }

    /// Store one finished call's outcome on its card and continue the loop.
    ///
    /// A late arrival after the user already stopped waiting for the call is
    /// ignored — the "stopped waiting" record must not be overwritten, and
    /// the loop already moved on.
    fn finish_tool(
        &mut self,
        msg_index: usize,
        call_index: usize,
        outcome: ToolOutcome,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.tool_state_mut(msg_index, call_index) {
            if state.cancelled {
                return;
            }
            state.result = Some(outcome.text);
            state.table = outcome.table;
            state.exit_code = outcome.exit_code;
            state.timed_out = outcome.timed_out;
            state.cancelled = outcome.cancelled;
            state.running = false;
            state.ran_for = state.started_at.map(|started| started.elapsed());
            // Synchronously-settling calls finish through here without any
            // click when the permission preset is `Allow` — the decision must
            // leave `Pending` or the approval buttons would stay on a card
            // that already has its result.
            if state.decision == ToolDecision::Pending {
                state.decision = ToolDecision::Allowed;
            }
        }
        self.settle_tool(msg_index, call_index, cx);
    }

    /// Notify once every 500ms while any card is running, so the elapsed
    /// readouts tick; the task per run self-terminates in the next tick
    /// after the last card settles (or when the panel dies). Overlapping
    /// tasks from concurrent runs no-op onto each other.
    fn spawn_elapsed_ticker(&self, cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                smol::Timer::after(Duration::from_millis(500)).await;
                let alive = this
                    .update(cx, |panel, cx| {
                        if panel.running_tool_count() == 0 {
                            return false;
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    return;
                }
            }
        })
        .detach();
    }

    /// Tool calls currently awaiting their result (the running cards the
    /// elapsed readout ticks for).
    fn running_tool_count(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|msg| msg.tool_calls.iter())
            .filter(|call| call.running)
            .count()
    }

    /// Snapshot all terminal panes currently belonging to this panel's tab.
    /// Must NOT be called while `CrabportApp` is mutably borrowed (i.e. not
    /// from `set_state`).
    fn snapshot_terminals(
        &self,
        cx: &App,
    ) -> Vec<(u64, TerminalDescriptor, AgentTerminalHandles)> {
        let Some(app) = self.session.app.upgrade() else {
            return Vec::new();
        };
        let Some((active_pane, panes)) = app.read(cx).tab_terminal_views(self.session.tab_id)
        else {
            return Vec::new();
        };
        panes
            .into_iter()
            .map(|(pane_id, view)| {
                let (handles, label) = view.read_with(cx, |v, _| {
                    let remote = v.remote_host();
                    let label = if remote.is_empty() {
                        t!("terminal.local_label").to_string()
                    } else {
                        remote.to_string()
                    };
                    (v.agent_handles(), label)
                });
                let desc = TerminalDescriptor {
                    id: pane_id.to_string(),
                    label,
                    cwd: handles.cwd.clone(),
                    is_active: pane_id == active_pane,
                    allow_exec_capture: handles.session.allow_exec_capture(),
                    allow_sftp: handles.session.allow_sftp(),
                    allow_tunnels: handles.tunnel_source.is_some(),
                };
                (pane_id, desc, handles)
            })
            .collect()
    }

    /// A cx-free snapshot of all terminal panes in this tab for the agent's
    /// tools, plus per-pane tunnel managers and the registry-command channel.
    /// `None` when the tab has no live terminal panes left.
    fn agent_session(&mut self, cx: &mut Context<Self>) -> Option<Arc<dyn AgentSession>> {
        let snapped = self.snapshot_terminals(cx);
        if snapped.is_empty() {
            return None;
        }
        self.cached_terminals = snapped.iter().map(|(_, d, _)| d.clone()).collect();
        let mut peers: Vec<(TerminalDescriptor, PaneSnapshot)> = Vec::with_capacity(snapped.len());
        let mut active_snap: Option<PaneSnapshot> = None;

        for (pane_id, desc, handles) in snapped {
            let manager = if let Some(existing) = self.tunnel_managers.get(&pane_id) {
                Some(existing.clone())
            } else if let Some(source) = handles.tunnel_source.clone() {
                let mgr = Arc::new(TunnelManager::new(source, Arc::new(|| {})));
                self.tunnel_managers.insert(pane_id, mgr.clone());
                Some(mgr)
            } else {
                None
            };
            let snap = PaneSnapshot { handles, manager };
            if desc.is_active {
                active_snap = Some(snap.clone());
            }
            peers.push((desc, snap));
        }

        let active = active_snap.or_else(|| peers.first().map(|(_, s)| s.clone()))?;
        Some(Arc::new(UiAgentSession::new(
            self.session.tab_id,
            active,
            peers,
            self.session.tunnels.clone(),
            self.session.registry_commands.clone(),
        )))
    }

    /// The state of one tool call, if that call exists.
    fn tool_state_mut(
        &mut self,
        msg_index: usize,
        call_index: usize,
    ) -> Option<&mut ToolCallState> {
        self.messages
            .get_mut(msg_index)?
            .tool_calls
            .get_mut(call_index)
            // The list snapshot holds `Rc` clones of every call; this is the
            // single place that mutates one, so the copy-on-write clone
            // happens here only when a card actually changes.
            .map(Rc::make_mut)
    }

    /// Store a decision plus its result, re-measure the card and continue
    /// the loop when nothing else is outstanding.
    fn settle_tool_result(
        &mut self,
        msg_index: usize,
        call_index: usize,
        result: String,
        decision: ToolDecision,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.tool_state_mut(msg_index, call_index) {
            state.decision = decision;
            state.result = Some(result);
            state.running = false;
        }
        self.settle_tool(msg_index, call_index, cx);
    }

    /// Re-measure one card's row — it just changed height, from buttons to a
    /// result or from a placeholder to real output — and let the model act on
    /// the results once every call of the turn has one.
    ///
    /// When the view was pinned to the bottom, pin it again: the card's new
    /// height would otherwise leave a gap below (a shrunk card) or push the
    /// fresh result out of view (a grown one).
    fn settle_tool(&mut self, msg_index: usize, call_index: usize, cx: &mut Context<Self>) {
        // A settled call folds its card to the header line (title + elapsed
        // + status icon), like the thinking section once a turn commits —
        // the result is a record now, not the focus; the user expands it
        // when they need to read the output.
        if let Some(state) = self.tool_state_mut(msg_index, call_index) {
            state.expanded = false;
        }
        // `is_list_at_bottom` reads the bounds the last frame rendered, i.e.
        // the position the user actually had before this change.
        let stick = self.is_list_at_bottom();
        self.remeasure_row(self.list_row_of_tool_call(msg_index, call_index));
        // Deferred, not immediate: the row's new height is only measured
        // during the next layout pass, and a scroll issued now would land at
        // the *old* bottom — just short of the fresh result. The render
        // applies the scroll after re-splicing, against the new measurements.
        if stick {
            self.scroll_to_end_pending = true;
        }
        self.refresh_context_used();
        self.maybe_continue_after_tools(cx);
        cx.notify();
    }

    /// Send the resolved tool results back to the model, so it can act on
    /// them — compacting the history first when the next request would eat
    /// too much of the model's context window.
    ///
    /// There is deliberately no cap on how many rounds a turn may take: every
    /// call is approved by the user before it runs, so the loop only continues
    /// while they keep saying yes — and they can stop it at any point with the
    /// composer's stop button.
    fn continue_after_tools(&mut self, cx: &mut Context<Self>) {
        // One turn at a time. Settling a chain of calls asks to continue once
        // per call, and the first request already carries every result that
        // exists — starting a second stream here would send a duplicate.
        if self.stream.is_some() || self.compaction.is_some() {
            return;
        }
        self.refresh_context_used();
        if self.needs_compaction() && self.start_compaction(cx) {
            // The compaction round sends the held-up request itself once the
            // summary lands.
            return;
        }
        self.start_turn(cx);
    }

    /// Build the request from the current history and start streaming it.
    fn start_turn(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = ai::resolve_provider_session(cx, &self.session_id) else {
            self.error = Some(t!("ai_panel.not_configured").to_string());
            cx.notify();
            return;
        };
        self.cached_terminals = self
            .snapshot_terminals(cx)
            .into_iter()
            .map(|(_, d, _)| d)
            .collect();
        let model = config::snapshot().ai.model;
        let mut request = ChatRequest::new(model).with_messages(self.wire_history());
        if self.mode == AiPanelMode::Agent {
            request = request.with_tools(agent_tools());
        }
        self.start_stream(provider, request, cx);
    }

    /// Open a native file picker and attach the chosen path(s) as badges in
    /// the composer.
    fn attach_files(&mut self, cx: &mut Context<Self>) {
        let weak = cx.entity().downgrade();
        pick_local_files(cx, move |paths, cx| {
            let _ = weak.update(cx, |panel, cx| panel.add_attached_files(paths, cx));
        });
    }

    /// The context window to budget against: what the endpoint advertised
    /// for the active model, or [`FALLBACK_CONTEXT_WINDOW`].
    fn context_window(&self) -> usize {
        let ai = config::snapshot().ai;
        ai.active_provider()
            .and_then(|entry| {
                self.model_windows
                    .get(&format!("{}|{}", entry.id, ai.model))
            })
            .copied()
            .unwrap_or(FALLBACK_CONTEXT_WINDOW)
    }

    /// Recompute [`Self::context_used`] — walks the whole history, so it runs
    /// when the conversation changes (per turn / per tool result), never per
    /// frame.
    fn refresh_context_used(&mut self) {
        let model = config::snapshot().ai.model;
        let mut request = ChatRequest::new(model).with_messages(self.wire_history());
        if self.mode == AiPanelMode::Agent {
            request = request.with_tools(agent_tools());
        }
        self.context_used = request.estimated_tokens();
    }

    /// Whether the next request would eat too much of the model's window.
    fn needs_compaction(&self) -> bool {
        self.context_used as f32 >= self.context_window() as f32 * COMPACT_AT
    }

    /// Summarize the older part of the conversation in place, then send the
    /// request that was waiting on it. This is the automatic context
    /// compaction that lets a long session keep going without the user ever
    /// managing history.
    ///
    /// Returns `true` once a round is in flight; `false` when there is
    /// nothing worth compacting (the caller should just run the turn).
    fn start_compaction(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(provider) = ai::resolve_provider_session(cx, &self.session_id) else {
            self.error = Some(t!("ai_panel.not_configured").to_string());
            cx.notify();
            return false;
        };
        let keep = (self.context_window() as f32 * COMPACT_KEEP) as usize;
        let cut = compaction_cut(&self.compact_turns(self.messages.len()), keep);
        if cut == 0 {
            // Everything is recent enough to keep — nothing to summarize.
            return false;
        }
        let transcript = compaction_transcript(&self.compact_turns(cut));
        let model = config::snapshot().ai.model;
        let request = ChatRequest::new(model).with_messages(vec![
            ChatMessage::system(COMPACTION_PROMPT),
            ChatMessage::user(transcript),
        ]);
        let stream = crabport_ai::spawn_chat_stream(Arc::new(provider), request);

        self.generation += 1;
        let generation = self.generation;
        self.compaction = Some(CompactionPlan {
            cut,
            stream: stream.clone(),
        });
        self.status = Some(t!("ai_panel.compacting").to_string());
        cx.notify();

        cx.spawn(async move |this, cx| {
            // Drain the events: the summary is in the final response, and an
            // unread channel would stall the worker thread.
            while stream.next_event().await.is_some() {}
            let outcome = stream.result().await;
            let _ = this.update(cx, |panel, cx| {
                if panel.generation == generation {
                    panel.finish_compaction(outcome, cx);
                }
            });
        })
        .detach();
        true
    }

    /// Apply a finished compaction round and start the turn it was holding
    /// up. A failed or stopped round leaves the history as it was — the turn
    /// then runs (and fails loudly) rather than being silently dropped.
    fn finish_compaction(
        &mut self,
        outcome: Result<ChatResponse, AiError>,
        cx: &mut Context<Self>,
    ) {
        let Some(plan) = self.compaction.take() else {
            return;
        };
        self.status = None;
        match outcome {
            Ok(response) => {
                let summary = response.message.content.trim().to_string();
                if summary.is_empty() {
                    self.error = Some(t!("ai_panel.compact_failed").to_string());
                } else {
                    self.apply_summary(plan.cut, summary, cx);
                }
            }
            Err(AiError::Cancelled) => {
                // A stop while compacting cancels the round *and* the turn it
                // was holding up: the user asked for nothing to happen. Their
                // message stays in the transcript, unanswered.
                cx.notify();
                return;
            }
            Err(err) => {
                self.error = Some(format!("{}: {err}", t!("ai_panel.compact_failed")));
            }
        }
        self.start_turn(cx);
    }

    /// The conversation as the compaction helpers see it: the first `count`
    /// turns, borrowed for the duration of one compaction decision.
    fn compact_turns(&self, count: usize) -> Vec<CompactTurn<'_>> {
        self.messages[..count]
            .iter()
            .map(|msg| CompactTurn {
                role: match msg.role {
                    DisplayRole::User => TurnRole::User,
                    DisplayRole::Assistant => TurnRole::Assistant,
                    DisplayRole::Summary => TurnRole::Summary,
                },
                content: &msg.content,
                tool_calls: msg
                    .tool_calls
                    .iter()
                    .map(|call| CompactCall {
                        name: &call.call.name,
                        arguments: &call.call.arguments,
                        result: call.result.as_deref(),
                    })
                    .collect(),
            })
            .collect()
    }

    /// Replace `messages[..cut]` with one summary turn. The transcript keeps
    /// its place — as a collapsed block at the top of the conversation — so
    /// the user can always see that history was compacted, and what it became.
    fn apply_summary(&mut self, cut: usize, summary: String, cx: &mut Context<Self>) {
        self.messages.drain(..cut);
        self.messages.insert(
            0,
            DisplayMessage {
                role: DisplayRole::Summary,
                content: summary.into(),
                reasoning: SharedString::default(),
                // Reused as the block's disclosure flag.
                reasoning_expanded: false,
                tool_calls: Vec::new(),
            },
        );
        // Every row shifted and the first one changed identity: drop the
        // cached measurements and let render re-splice to the new count.
        self.list_state.reset(0);
        self.scroll_to_end_pending = true;
        self.refresh_context_used();
        cx.notify();
    }

    /// Flip the compacted-history block's disclosure.
    fn toggle_summary(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.reasoning_expanded = !msg.reasoning_expanded;
            cx.notify();
        }
    }

    /// Stop a running call — the card's stop button. The command executors
    /// stop for real through their cancel token: a captured command is closed
    /// down (its output so far is kept) and a visible run stops being waited
    /// on, the command itself keeps running in the terminal for the user to
    /// interrupt. Tools without a stop token (fetch, SFTP waits, tunnel
    /// lifecycle) settle right here as "stopped waiting" — like a deny, the
    /// model hears about it and the loop moves on; a late outcome arriving
    /// through [`Self::finish_tool`]'s guard must not overwrite the record.
    fn stop_tool_call(&mut self, msg_index: usize, call_index: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_index, call_index) else {
            return;
        };
        if !state.running {
            return;
        }
        let cancellable = matches!(
            ToolKind::of(&state.call.name),
            ToolKind::ExecCapture | ToolKind::Run
        );
        state.cancel.cancel();
        if cancellable {
            // The executors' worker settles the card itself (kept output, the
            // cancelled marker); the card just shows its stop until then.
            cx.notify();
            return;
        }
        state.cancelled = true;
        state.table = None;
        state.result = Some(t!("ai_panel.tool_wait_stopped").to_string());
        state.running = false;
        state.ran_for = state.started_at.map(|started| started.elapsed());
        self.settle_tool(msg_index, call_index, cx);
    }

    /// Fold/unfold one tool card (the header row is the click target, like
    /// the thinking block). A card that still needs attention — pending
    /// approval or running — cannot fold: its buttons and status are the
    /// whole point.
    fn toggle_tool_card(&mut self, msg_index: usize, call_index: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_index, call_index) else {
            return;
        };
        if state.running || state.decision == ToolDecision::Pending {
            return;
        }
        state.expanded = !state.expanded;
        let stick = self.is_list_at_bottom();
        self.remeasure_row(self.list_row_of_tool_call(msg_index, call_index));
        if stick {
            self.scroll_to_end_pending = true;
        }
        cx.notify();
    }

    /// Continue the loop when every tool call has produced a result; wait
    /// otherwise (a second call may still be running, or await the user).
    fn maybe_continue_after_tools(&mut self, cx: &mut Context<Self>) {
        if self
            .messages
            .iter()
            .flat_map(|msg| msg.tool_calls.iter())
            .any(|call| call.result.is_none())
        {
            return;
        }
        self.continue_after_tools(cx);
    }

    /// Commit an assistant turn unless both streams (answer and reasoning)
    /// are blank.
    fn push_partial(
        &mut self,
        content: String,
        reasoning: String,
        tool_calls: Vec<Rc<ToolCallState>>,
    ) {
        if content.trim().is_empty() && reasoning.trim().is_empty() && tool_calls.is_empty() {
            return;
        }
        self.messages.push(DisplayMessage {
            role: DisplayRole::Assistant,
            content: content.into(),
            reasoning: reasoning.into(),
            // Disclosure starts collapsed; the live streaming tail shows
            // reasoning in full while it streams.
            reasoning_expanded: false,
            tool_calls,
        });
        // The committed block (Markdown) replaces the streaming tail (plain
        // text) at the same list index, usually with a different height —
        // drop the cached row measurement so the list re-measures it, and
        // keep the view pinned when the user was at the bottom (deferred to
        // render — see `settle_tool`).
        let stick = self.is_list_at_bottom();
        self.remeasure_row(self.list_row_of_message(self.messages.len() - 1));
        if stick {
            self.scroll_to_end_pending = true;
        }
    }

    /// Flip one turn's thinking disclosure (the whole header row is the
    /// click target, matching Zed's thinking block).
    fn toggle_thinking(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(msg) = self.messages.get_mut(index) {
            msg.reasoning_expanded = !msg.reasoning_expanded;
            cx.notify();
        }
    }

    /// Number of rows the conversation list holds right now: one per
    /// committed turn, one per tool call (cards sit between turns), and one
    /// for the live streaming tail while there is one.
    ///
    /// The list state is keyed by these rows, so **every** place that splices
    /// or measures a row has to agree with this count — a card that the count
    /// doesn't know about is a card the list never renders.
    fn list_row_count(&self) -> usize {
        self.messages.len()
            + self.total_tool_calls()
            // One row for the whole live stream — the "responding" spinner
            // before the first token, the streaming tail after it (and while
            // a finished turn's reveal is still draining).
            + usize::from(self.stream.is_some() || self.finish_pending.is_some())
    }

    /// Total tool calls across the conversation (one card row each).
    fn total_tool_calls(&self) -> usize {
        self.messages.iter().map(|msg| msg.tool_calls.len()).sum()
    }

    /// List row index of `messages[msg_index]`.
    fn list_row_of_message(&self, msg_index: usize) -> usize {
        msg_index
            + self
                .messages
                .iter()
                .take(msg_index)
                .map(|msg| msg.tool_calls.len())
                .sum::<usize>()
    }

    /// List row index of the card for one tool call.
    fn list_row_of_tool_call(&self, msg_index: usize, call_ix: usize) -> usize {
        self.list_row_of_message(msg_index) + 1 + call_ix
    }

    /// Re-measure one row: drop its cached measurement so the next frame lays
    /// it out again (used when a card grows from buttons into a result, or a
    /// turn's content changes identity).
    fn remeasure_row(&self, row: usize) {
        let known = self.list_state.item_count();
        if row < known {
            self.list_state.splice(row..row + 1, 1);
        }
    }

    /// Whether the message list is scrolled to (or within 4px of) the
    /// bottom. Derived from the last item's rendered bounds: when the last
    /// item is rendered and its bottom edge is at/below the viewport's, the
    /// view is pinned to the end.
    fn is_list_at_bottom(&self) -> bool {
        let count = self.list_state.item_count();
        if count == 0 {
            return true;
        }
        self.list_state
            .bounds_for_item(count - 1)
            .is_some_and(|bounds| {
                bounds.bottom() <= self.list_state.viewport_bounds().bottom() + px(4.0)
            })
    }

    /// Pin the virtualized list to the very end. A scroll target of
    /// `item_count` clamps to the bottom (`scroll_to` clamps the index and
    /// zeroes the in-item offset).
    fn scroll_list_to_end(&self) {
        self.list_state.scroll_to(ListOffset {
            item_ix: self.list_state.item_count(),
            offset_in_item: px(0.),
        });
    }

    /// Snapshot of the conversation for the virtualized list's render
    /// closure, which cannot borrow the view. Rebuilt each render; the
    /// string clones are cheap relative to element layout.
    /// Snapshot of the conversation for the virtualized list's render
    /// closure, which cannot borrow the view. `cwd` is the terminal's
    /// last-reported working directory (resolved by `render`, which has
    /// `cx`); tool cards show it on `execute` requests.
    ///
    /// Rows and messages are *different* indices: a message with tool calls
    /// is followed by one card row per call, so `messages[ix]` is not
    /// `items[ix]`. Cards carry the message index they belong to (for the
    /// approve/deny callbacks) and the assistant rows carry theirs (for the
    /// thinking toggle) — mixing the two is what made every approval after
    /// the first one land on a message that doesn't exist.
    fn message_items(&self, terminals: &[TerminalDescriptor]) -> Vec<MessageItem> {
        let multi_pane = terminals.len() > 1;
        let active_term = terminals
            .iter()
            .find(|t| t.is_active)
            .or_else(|| terminals.first());
        let mut items: Vec<MessageItem> = Vec::with_capacity(self.list_row_count());
        for (message_ix, msg) in self.messages.iter().enumerate() {
            items.push(match msg.role {
                DisplayRole::User => MessageItem::User {
                    content: msg.content.clone(),
                },
                DisplayRole::Summary => MessageItem::Summary {
                    message_ix,
                    text: msg.content.clone(),
                    expanded: msg.reasoning_expanded,
                },
                DisplayRole::Assistant => MessageItem::Assistant {
                    message_ix,
                    reasoning: msg.reasoning.clone(),
                    content: msg.content.clone(),
                    reasoning_expanded: msg.reasoning_expanded,
                },
            });
            // One row per tool call, right after the turn that asked for it —
            // approvals are the only interactive thing in the conversation, so
            // they get their own row rather than being buried in the assistant
            // bubble.
            for (call_ix, call) in msg.tool_calls.iter().enumerate() {
                let kind = ToolKind::of(&call.call.name);
                let is_terminal_scoped = call.call.name != "terminal_list"
                    && matches!(
                        kind,
                        ToolKind::TerminalRead
                            | ToolKind::ExecCapture
                            | ToolKind::Run
                            | ToolKind::Tunnel
                            | ToolKind::Sftp
                    );
                let explicit_target = call
                    .arg_str("terminal")
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let matched_term = explicit_target
                    .and_then(|raw| {
                        let norm = raw
                            .strip_prefix("pane-")
                            .or_else(|| raw.strip_prefix('#'))
                            .unwrap_or(raw);
                        terminals
                            .iter()
                            .find(|d| d.id == norm || d.label.eq_ignore_ascii_case(raw))
                            .or_else(|| {
                                let needle = raw.to_ascii_lowercase();
                                let mut matches = terminals
                                    .iter()
                                    .filter(|d| d.label.to_ascii_lowercase().contains(&needle));
                                let first = matches.next()?;
                                if matches.next().is_none() {
                                    Some(first)
                                } else {
                                    None
                                }
                            })
                    })
                    .or(active_term);
                let target_terminal = if is_terminal_scoped && (multi_pane || explicit_target.is_some())
                {
                    match (explicit_target, matched_term) {
                        (_, Some(desc)) => Some(SharedString::from(format!(
                            "#{} · {}",
                            desc.id, desc.label
                        ))),
                        (Some(raw), None) => Some(SharedString::from(raw.to_string())),
                        (None, None) => None,
                    }
                } else {
                    None
                };
                let target_pane_id = matched_term.and_then(|d| d.id.parse::<u64>().ok());
                let target_cwd = matched_term
                    .and_then(|d| d.cwd.as_deref())
                    .map(SharedString::new);
                let tunnel = if kind == ToolKind::Tunnel {
                    let mgr = target_pane_id
                        .and_then(|pid| self.tunnel_managers.get(&pid))
                        .or_else(|| self.tunnel_managers.values().next());
                    call.arg_str("tunnel_id").map(|token| {
                        // `a…` ids resolve against this panel's own agent (the
                        // tunnels it defined); `t…` ids against the Tunnels-page
                        // registry (host-scoped; anything else shows the token
                        // untouched).
                        self.agent
                            .describe_tunnel_token(mgr, token)
                            .unwrap_or_else(|| {
                                let known = token
                                    .strip_prefix('t')
                                    .and_then(|number| number.parse::<i64>().ok())
                                    .and_then(|config_id| {
                                        self.session
                                            .tunnels
                                            .list()
                                            .into_iter()
                                            .find(|view| view.id == config_id)
                                    });
                                match known {
                                    Some(view) => {
                                        format!("{} {} ({})", token, view.name, view.kind.as_str())
                                    }
                                    None => token.to_string(),
                                }
                            })
                    })
                } else {
                    None
                };
                items.push(MessageItem::Tool {
                    message_ix,
                    call_ix,
                    state: Rc::clone(call),
                    cwd: target_cwd,
                    target_terminal,
                    tunnel,
                });
            }
        }
        if self.stream.is_some() || self.finish_pending.is_some() {
            items.push(MessageItem::Streaming {
                reasoning: SharedString::new(self.stream_reasoning.as_str()),
                content: SharedString::new(self.stream_buf.as_str()),
                streaming: self.stream.is_some(),
            });
        }
        items
    }

    /// Fetch one provider's model list (blocking HTTP offloaded to a
    /// background thread), sorted + deduped into `models_by_provider`.
    fn fetch_models(&mut self, provider_id: String, cx: &mut Context<Self>) {
        let ai_cfg = config::snapshot().ai;
        let Some(entry) = ai_cfg.providers.iter().find(|p| p.id == provider_id) else {
            return;
        };
        let Some(provider) = ai::resolve_entry(cx, entry) else {
            // Endpoint or key not usable (yet) — not an error for the
            // panel; the not-configured hint covers it.
            return;
        };
        self.fetching_count += 1;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = smol::unblock(move || provider.list_models()).await;
            let _ = this.update(cx, |panel, cx| {
                panel.fetching_count = panel.fetching_count.saturating_sub(1);
                match result {
                    Ok(models) => {
                        // Remember each model's advertised context window —
                        // the budget automatic compaction runs against.
                        let mut fetched_windows: Vec<(String, usize)> = Vec::new();
                        for model in &models {
                            if let Some(window) = model.context_window {
                                fetched_windows.push((model.id.clone(), window));
                                panel
                                    .model_windows
                                    .insert(format!("{provider_id}|{}", model.id), window);
                            }
                        }
                        let mut ids: Vec<String> =
                            models.into_iter().map(|model| model.id).collect();
                        ids.sort();
                        ids.dedup();
                        record_model_catalog(&provider_id, &ids, &fetched_windows);
                        panel.models_by_provider.insert(provider_id, ids);
                        panel.refresh_context_used();
                    }
                    Err(err) => {
                        panel.error = Some(format!("{}: {err}", t!("ai_panel.fetch_failed")));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for AiPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = cx.entity().clone();
        let ai_cfg = config::snapshot().ai;
        // Compaction counts as busy: the held-up turn can only start once it
        // lands, and the stop button must be able to call it off.
        let busy = self.stream.is_some() || self.compaction.is_some();

        // --- Combined provider·model items ---
        //
        // One flat list: every configured provider's fetched models as
        // `"{provider} · {model}"` rows; a provider whose list hasn't
        // arrived yet contributes its currently-selected model (if any) so
        // the picker can still show the active selection.
        let active_id = ai_cfg
            .active_provider()
            .map(|p| p.id.clone())
            .unwrap_or_default();
        let mut items: Vec<ComboItem> = Vec::new();
        let mut labels: Vec<(String, Option<&'static str>)> = Vec::new();
        for entry in &ai_cfg.providers {
            let prefix = picker_prefix(entry);
            let models = self.models_by_provider.get(&entry.id);
            let mut pushed = false;
            if let Some(models) = models {
                for model in models {
                    let icon = crate::icons::ai_model_icon(
                        model,
                        &entry.name,
                        &entry.provider_type,
                        &entry.base_url,
                    );
                    labels.push((format!("{}: {}", prefix, model), icon));
                    items.push(ComboItem {
                        provider_id: entry.id.clone(),
                        model: model.clone(),
                    });
                    pushed = true;
                }
            }
            // Keep the selection visible even before/without a fetch.
            if !pushed && entry.id == active_id && !ai_cfg.model.trim().is_empty() {
                let icon = crate::icons::ai_model_icon(
                    &ai_cfg.model,
                    &entry.name,
                    &entry.provider_type,
                    &entry.base_url,
                );
                labels.push((format!("{}: {}", prefix, ai_cfg.model), icon));
                items.push(ComboItem {
                    provider_id: entry.id.clone(),
                    model: ai_cfg.model.clone(),
                });
            }
        }
        let selected_idx = items
            .iter()
            .position(|it| it.provider_id == active_id && it.model == ai_cfg.model);
        let mut combo = Dropdown::new("ai-panel-combo")
            .is_open(self.combo_open)
            // The picker sits at the window bottom — open upward so the
            // menu isn't clipped by the viewport edge — and uses the
            // compact trigger to match the input area's density.
            .open_upward()
            .compact()
            .placeholder(if self.fetching_count > 0 {
                t!("ai_panel.fetching").to_string()
            } else {
                t!("ai_panel.model").to_string()
            });
        if let Some(idx) = selected_idx {
            combo = combo.selected(idx);
        }
        if let Some(search) = self.combo_search.clone() {
            combo = combo.searchable(search);
        }
        for (label, icon) in &labels {
            combo = combo.item_with_color_icon(label.clone(), *icon);
        }
        let combo = combo
            .on_toggle({
                let h = handle.clone();
                move |_w, cx| {
                    h.update(cx, |panel, cx| {
                        panel.combo_open = !panel.combo_open;
                        if panel.combo_open {
                            panel.host_picker_open = false;
                        }
                        cx.notify();
                    });
                }
            })
            .on_change({
                let h = handle.clone();
                let items = items.clone();
                let search = self.combo_search.clone();
                move |idx, w, cx| {
                    if let Some(item) = items.get(idx) {
                        let provider_id = item.provider_id.clone();
                        let model = item.model.clone();
                        let _ = config::update(|cfg| {
                            cfg.ai.active = provider_id;
                            cfg.ai.model = model;
                        });
                    }
                    // The dropdown filters from this box but never clears
                    // it — reset so the next open starts unfiltered.
                    if let Some(search) = &search {
                        search.update(cx, |state, cx| state.set_value("", w, cx));
                    }
                    h.update(cx, |panel, cx| {
                        panel.combo_open = false;
                        cx.notify();
                    });
                }
            });

        // --- Conversation ---
        //
        // Per-message blocks, closely following Zed's agent panel layout:
        // user turns render as boxed bubbles, assistant turns as unlabeled
        // content with a thinking section (header + left-rail indent) above
        // the answer. Each block is its own selectable Markdown `TextView` —
        // like Zed, selection is per message — and unchanged text skips
        // re-parsing. A newly created TextView parses immediately (no
        // debounce on first paint), so committing a streamed turn has no
        // visible gap. The live streaming tail stays as plain elements:
        // the TextView coalesces changes behind a 200ms debounce, which
        // would hide tokens until the stream pauses.
        // Compact Markdown typography. The bare default would render body
        // text at 16px with the stock heading scale (h1 = 2rem ≈ 32px) and
        // 1rem paragraph gaps — a document, not a chat sidebar. Ambient
        // `text_size` on each row's wrapper pins the body size; the style
        // handles what ambient size can't reach.
        let md_style = TextViewStyle {
            highlight_theme: cx.theme().highlight_theme.clone(),
            is_dark: true,
            paragraph_gap: rems(0.6),
            heading_base_font_size: px(CONVERSATION_TEXT_SIZE),
            heading_font_size: Some(Arc::new(|level: u8, base: Pixels| match level {
                1 => base * 1.3,
                2 => base * 1.2,
                3 => base * 1.12,
                4 => base * 1.06,
                _ => base,
            })),
            code_block: StyleRefinement::default().p_2().text_size(px(12.)),
            ..Default::default()
        };
        let has_conversation = !self.messages.is_empty()
            || self.stream.is_some()
            || self.finish_pending.is_some()
            || !self.queue.is_empty();
        let not_configured = !ai::configured(cx);

        // --- Virtualized conversation ---
        //
        // Only the rows intersecting the viewport (plus overdraw) are
        // rendered and laid out each frame, so scrolling cost no longer
        // grows with the conversation. The row count is synced here, in
        // render: `splice` rather than `reset`, because `reset` drops the
        // logical scroll position (the view would jump back to the top).
        let item_count = self.list_row_count();
        let known = self.list_state.item_count();
        if known < item_count {
            self.list_state.splice(known..known, item_count - known);
        } else if known > item_count {
            self.list_state.splice(item_count..known, 0);
        }
        // A compaction rewrote the conversation from the top; now that the
        // row count matches the new history, put the view at the end.
        if self.scroll_to_end_pending {
            self.scroll_to_end_pending = false;
            self.scroll_list_to_end();
        }
        // The list's render closure cannot borrow the view, so rows are
        // built from a per-frame snapshot plus a weak handle (used by the
        // thinking disclosures).
        // Snapshot the tab's live terminals (id, label, cwd, active, OS) once
        // per frame for both tool cards and the composer's target host chip.
        let snapped_terminals = self.snapshot_terminals(cx);
        let pane_choices: Vec<(u64, String, Option<String>, Option<&'static str>, bool)> =
            snapped_terminals
                .iter()
                .map(|(pane_id, d, handles)| {
                    let os_icon = handles
                        .session
                        .monitor()
                        .and_then(|m| m.metrics().os_id)
                        .and_then(|id| crate::icons::os_icon(&id));
                    (*pane_id, d.label.clone(), d.cwd.clone(), os_icon, d.is_active)
                })
                .collect();
        let active_host_info = pane_choices
            .iter()
            .find(|(_, _, _, _, active)| *active)
            .or_else(|| pane_choices.first())
            .cloned();
        let terminals: Vec<TerminalDescriptor> = snapped_terminals
            .into_iter()
            .map(|(_, d, _)| d)
            .collect();
        let items: Rc<Vec<MessageItem>> = Rc::new(self.message_items(&terminals));
        let item_entity = cx.entity().downgrade();
        let item_style = md_style.clone();
        let list_el = list(self.list_state.clone(), move |ix, window, cx| {
            render_list_item(ix, items.as_slice(), &item_entity, &item_style, window, cx)
        });

        // --- Bottom floating composer card ---
        let input_focused = self
            .input
            .as_ref()
            .is_some_and(|state| state.read(cx).focus_handle(cx).is_focused(_window));
        let input_el: AnyElement = match &self.input {
            Some(state) => {
                let h_paste = handle.clone();
                let on_files: crate::clipboard::FilePasteHandler =
                    Rc::new(move |paths, _w, cx| {
                        h_paste.update(cx, |panel, cx| {
                            panel.add_attached_files(paths, cx);
                        });
                    });
                crate::clipboard::attach_textarea_paste_with_files(
                    Textarea::new(state)
                        .appearance(false)
                        .bordered(false)
                        .with_size(Size::XSmall),
                    state.clone(),
                    crate::clipboard::PasteContext::AiChat,
                    self.image_paste_resolver.clone(),
                    Some(on_files),
                )
                .into_any_element()
            }
            None => div().into_any_element(),
        };
        let send_disabled = self.input_empty && self.attached_files.is_empty();
        let h_remove_file = handle.clone();
        let attached_files_row = self.attached_files.render_row(
            "ai-composer-file",
            true,
            px(10.0),
            Rc::new(move |path, cx| {
                h_remove_file.update(cx, |panel, cx| panel.remove_attached_file(&path, cx));
            }),
            _window,
            cx,
        );
        let queue_rows: AnyElement = if self.queue.is_empty() {
            div().into_any_element()
        } else {
            let count = self.queue.len();
            let mut col = div().flex().flex_col().gap_0p5().pb_1();
            for (index, text) in self.queue.iter().enumerate() {
                let is_tail = index + 1 == count;
                let h_edit = handle.clone();
                let h_del = handle.clone();
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded(RADIUS_SM)
                    .bg(rgba((surface_hover() << 8) | 0x80))
                    .child(
                        svg()
                            .path("icons/clock.svg")
                            .size(px(12.0))
                            .text_color(rgb(text_muted()))
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(CONVERSATION_TEXT_SIZE - 1.0))
                            .text_color(rgb(text_primary()))
                            .child(text.clone()),
                    );
                if is_tail {
                    row = row.child(
                        Button::new(ElementId::Name(format!("ai-queue-edit-{index}").into()))
                            .icon("icons/square-pen.svg")
                            .icon_color(text_muted())
                            .flex_shrink_0()
                            .size_6()
                            .centered(true)
                            .on_click(move |_e, win, cx| {
                                h_edit.update(cx, |panel, cx| panel.edit_queued(index, win, cx));
                            }),
                    );
                }
                row = row.child(
                    Button::new(ElementId::Name(format!("ai-queue-del-{index}").into()))
                        .icon("icons/x.svg")
                        .icon_color(text_muted())
                        .flex_shrink_0()
                        .size_6()
                        .centered(true)
                        .on_click(move |_e, _win, cx| {
                            h_del.update(cx, |panel, cx| {
                                if index < panel.queue.len() {
                                    panel.queue.remove(index);
                                    cx.notify();
                                }
                            });
                        }),
                );
                col = col.child(row);
            }
            col.into_any_element()
        };

        // Target host / split-pane selector pill at the top of the composer card.
        let can_switch_pane = pane_choices.len() > 1;
        let host_picker_open = self.host_picker_open && can_switch_pane;
        let host_picker_presence = Presence::new(
            ElementId::Name("ai-host-picker-presence".into()),
            host_picker_open,
            duration_fast(),
            EASE_FLUID,
        )
        .sample(_window, cx);
        let host_picker_popup: Option<AnyElement> = if host_picker_presence.is_mounted() {
            let p = host_picker_presence.progress.clamp(0.0, 1.0);
            let app_weak = self.session.app.clone();
            let tab_id = self.session.tab_id;
            let mut rows = div().flex().flex_col().gap_0p5().p_1();
            for (pane_id, label, cwd, os_icon, is_active) in &pane_choices {
                let pane_id = *pane_id;
                let is_active = *is_active;
                let os_icon = *os_icon;
                let h = handle.clone();
                let app_weak = app_weak.clone();
                let row_id = ElementId::Name(format!("ai-host-opt-{pane_id}").into());
                let rest_bg = if is_active {
                    rgba((surface_active() << 8) | 0xA0)
                } else {
                    rgba(0x00000000)
                };
                let hover_bg = rgb(surface_active());
                rows = rows.child(
                    div()
                        .id(row_id.clone())
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(RADIUS_SM)
                        .bg(rest_bg)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .with_transition(row_id)
                        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                            if *hovered {
                                el.bg(hover_bg)
                            } else {
                                el.bg(rest_bg)
                            }
                        })
                        .on_click(move |_e, _w, cx| {
                            cx.stop_propagation();
                            if let Some(app) = app_weak.upgrade() {
                                app.update(cx, |app, cx| {
                                    app.focus_pane(tab_id, pane_id, cx);
                                });
                            }
                            h.update(cx, |panel, cx| {
                                panel.host_picker_open = false;
                                cx.notify();
                            });
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .min_w_0()
                                .flex_1()
                                .child(if let Some(icon) = os_icon {
                                    crate::icons::color_icon(icon, px(13.0)).into_any_element()
                                } else {
                                    svg()
                                        .path("icons/square-terminal.svg")
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .text_color(rgb(text_muted()))
                                        .into_any_element()
                                })
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(if is_active {
                                            FontWeight::MEDIUM
                                        } else {
                                            FontWeight::NORMAL
                                        })
                                        .text_color(rgb(text_primary()))
                                        .child(label.clone()),
                                )
                                .when_some(cwd.clone().filter(|c| !c.is_empty()), |el, cwd| {
                                    el.child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(px(10.5))
                                            .text_color(rgb(text_muted()))
                                            .child(cwd),
                                    )
                                }),
                        )
                        .when(is_active, |el| {
                            el.child(
                                svg()
                                    .path("icons/check.svg")
                                    .size(px(11.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(input_border_focused())),
                            )
                        }),
                );
            }
            Some(
                div()
                    .absolute()
                    .left_0()
                    .bottom_full()
                    .mb(px(4.0 - (1.0 - p) * 6.0))
                    .min_w(px(200.0))
                    .max_w(px(280.0))
                    .rounded(RADIUS_MD)
                    .bg(rgb(command_bg()))
                    .border_1()
                    .border_color(rgb(border()))
                    .shadow_md()
                    .opacity(p)
                    .when(host_picker_open, |el| el.occlude())
                    .child(rows)
                    .into_any_element(),
            )
        } else {
            None
        };

        let host_pill_el: Option<AnyElement> =
            active_host_info.map(|(_, host_label, _, os_icon, _)| {
                let h = handle.clone();
                let chip_id = ElementId::Name("ai-composer-host-chip".into());
                let rest_bg = rgba((surface_hover() << 8) | 0xB8);
                let hover_bg = rgb(surface_active());
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .items_center()
                    .when_some(host_picker_popup, |el, popup| el.child(popup))
                    .child(
                        div()
                            .id(chip_id.clone())
                            .max_w(px(220.0))
                            .h(px(22.0))
                            .px_2()
                            .rounded(RADIUS_SM)
                            .bg(rest_bg)
                            .border_1()
                            .border_color(rgba((border() << 8) | 0x99))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .when(can_switch_pane, |el| {
                                el.cursor_pointer().on_click(move |_e, _w, cx| {
                                    cx.stop_propagation();
                                    h.update(cx, |panel, cx| {
                                        panel.host_picker_open = !panel.host_picker_open;
                                        if panel.host_picker_open {
                                            panel.combo_open = false;
                                        }
                                        cx.notify();
                                    });
                                })
                            })
                            .with_transition(chip_id)
                            .transition_on_hover(
                                duration_fast(),
                                EASE_STANDARD,
                                move |hovered, el| {
                                    if can_switch_pane && *hovered {
                                        el.bg(hover_bg)
                                    } else {
                                        el.bg(rest_bg)
                                    }
                                },
                            )
                            .child(if let Some(icon) = os_icon {
                                crate::icons::color_icon(icon, px(13.0)).into_any_element()
                            } else {
                                svg()
                                    .path("icons/square-terminal.svg")
                                    .size(px(12.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(text_muted()))
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(text_primary()))
                                    .child(host_label),
                            )
                            .when(can_switch_pane, |el| {
                                el.child(
                                    svg()
                                        .path("icons/chevron-down.svg")
                                        .size(px(11.0))
                                        .flex_shrink_0()
                                        .text_color(rgb(text_muted())),
                                )
                            }),
                    )
                    .into_any_element()
            });

        // Animated Mode toggle pill (`Ask` ↔ `Agent`), built on
        // `Button::animated_label` so label width, cross-fade, background,
        // border, and text color ease smoothly just like Sync Input.
        let is_agent_mode = self.mode == AiPanelMode::Agent;
        let mode_rest_bg = ((surface_hover() & 0x00FF_FFFF) << 8) | 0xB8;
        let mode_active_bg = ((input_border_focused() & 0x00FF_FFFF) << 8) | 0x24;
        let mode_hover_bg = if is_agent_mode {
            ((input_border_focused() & 0x00FF_FFFF) << 8) | 0x3D
        } else {
            ((surface_active() & 0x00FF_FFFF) << 8) | 0xFF
        };
        let mode_rest_border = ((border() & 0x00FF_FFFF) << 8) | 0x99;
        let mode_active_border = ((input_border_focused() & 0x00FF_FFFF) << 8) | 0x78;
        let mode_btn = {
            let h = handle.clone();
            Button::new("ai-composer-mode-toggle")
                .icon(if is_agent_mode {
                    "icons/bot.svg"
                } else {
                    "icons/message-square.svg"
                })
                .icon_size(px(12.5))
                .icon_color(if is_agent_mode {
                    input_border_focused()
                } else {
                    text_muted()
                })
                .text_selected_color(input_border_focused())
                .selected(is_agent_mode)
                .animated_label(
                    t!("ai_panel.mode_ask").to_string(),
                    t!("ai_panel.mode_agent").to_string(),
                )
                .bg(mode_rest_bg)
                .bg_hover(mode_hover_bg)
                .bg_selected(mode_active_bg)
                .border_color(mode_rest_border)
                .border_selected_color(mode_active_border)
                .centered(true)
                .w_auto()
                .h(px(24.0))
                .px_2()
                .rounded(RADIUS_SM)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .flex_shrink_0()
                .on_click(move |_e, _w, cx| {
                    cx.stop_propagation();
                    h.update(cx, |panel, cx| {
                        panel.mode = match panel.mode {
                            AiPanelMode::Agent => AiPanelMode::Ask,
                            AiPanelMode::Ask => AiPanelMode::Agent,
                        };
                        cx.notify();
                    });
                })
        };

        // Attach local file path button (Lucide `paperclip.svg`), matching the
        // rounded-rectangle cadence of Blocks composer controls.
        let attach_btn_id = ElementId::Name("ai-composer-attach-btn".into());
        let attach_rest_bg = rgba(0x00000000);
        let attach_hover_bg = rgba((surface_hover() << 8) | 0xD0);
        let attach_btn = {
            let h = handle.clone();
            div()
                .id(attach_btn_id.clone())
                .size(px(24.0))
                .rounded(RADIUS_MD)
                .bg(attach_rest_bg)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .with_transition(attach_btn_id)
                .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                    if *hovered {
                        el.bg(attach_hover_bg)
                    } else {
                        el.bg(attach_rest_bg)
                    }
                })
                .on_click(move |_e, _w, cx| {
                    cx.stop_propagation();
                    h.update(cx, |panel, cx| panel.attach_files(cx));
                })
                .child(
                    svg()
                        .path("icons/paperclip.svg")
                        .size(px(13.0))
                        .text_color(rgb(text_muted())),
                )
        };

        // Rounded-rectangle Send / Stop button matching the Blocks composer's
        // translucent tinted button style (`size(24px)`, `RADIUS_MD`).
        let action_btn: AnyElement = if busy && self.queue.is_empty() {
            let red = term_red();
            let h = handle.clone();
            let id = ElementId::Name("ai-panel-cancel".into());
            let rest_bg = rgba((red << 8) | 0x24);
            let hover_bg = rgba((red << 8) | 0x3D);
            div()
                .id(id.clone())
                .size(px(24.0))
                .rounded(RADIUS_MD)
                .bg(rest_bg)
                .border_1()
                .border_color(rgba((red << 8) | 0x88))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .with_transition(id)
                .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                    if *hovered {
                        el.bg(hover_bg)
                    } else {
                        el.bg(rest_bg)
                    }
                })
                .on_click(move |_e, _w, cx| {
                    cx.stop_propagation();
                    h.update(cx, |panel, _cx| panel.stop());
                })
                .child(
                    svg()
                        .path("icons/square.svg")
                        .size(px(10.0))
                        .text_color(rgb(red)),
                )
                .into_any_element()
        } else if busy {
            let h = handle.clone();
            let id = ElementId::Name("ai-panel-send-queued".into());
            let accent = input_border_focused();
            let rest_bg = rgba((accent << 8) | 0x24);
            let hover_bg = rgba((accent << 8) | 0x44);
            div()
                .id(id.clone())
                .size(px(24.0))
                .rounded(RADIUS_MD)
                .bg(rest_bg)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .cursor_pointer()
                .with_transition(id)
                .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                    if *hovered {
                        el.bg(hover_bg)
                    } else {
                        el.bg(rest_bg)
                    }
                })
                .on_click(move |_e, _w, cx| {
                    cx.stop_propagation();
                    h.update(cx, |panel, cx| panel.send_queued_cancel_run(cx));
                })
                .child(
                    svg()
                        .path("icons/send-horizontal.svg")
                        .size(px(12.5))
                        .text_color(rgb(accent)),
                )
                .into_any_element()
        } else {
            let h = handle.clone();
            let id = ElementId::Name("ai-panel-send".into());
            let accent = input_border_focused();
            let rest_bg = if send_disabled {
                rgba((surface_hover() << 8) | 0x90)
            } else {
                rgba((accent << 8) | 0x24)
            };
            let hover_bg = if send_disabled {
                rgba((surface_hover() << 8) | 0x90)
            } else {
                rgba((accent << 8) | 0x44)
            };
            let icon_col = if send_disabled {
                rgb(text_muted())
            } else {
                rgb(accent)
            };
            div()
                .id(id.clone())
                .size(px(24.0))
                .rounded(RADIUS_MD)
                .bg(rest_bg)
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .when(!send_disabled, |el| {
                    el.cursor_pointer().on_click(move |_e, _w, cx| {
                        cx.stop_propagation();
                        h.update(cx, |panel, cx| panel.send(cx));
                    })
                })
                .when(send_disabled, |el| el.opacity(0.6))
                .with_transition(id)
                .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                    if !send_disabled && *hovered {
                        el.bg(hover_bg)
                    } else {
                        el.bg(rest_bg)
                    }
                })
                .child(
                    svg()
                        .path("icons/send-horizontal.svg")
                        .size(px(12.5))
                        .text_color(icon_col),
                )
                .into_any_element()
        };

        let composer_border = if input_focused {
            rgba((input_border_hover() << 8) | 0xEE)
        } else {
            rgba((border() << 8) | 0xCC)
        };

        let mut root = div().size_full().flex().flex_col().min_h_0();
        if has_conversation {
            root = root.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(list_el.size_full())
                    .child(crate::components::scroll::ScrollbarOverlay::vertical(
                        "ai-conversation-scrollbar",
                        self.list_state.clone(),
                    )),
            );
        } else {
            root = root.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        svg()
                            .path("icons/sparkles.svg")
                            .size(px(20.0))
                            .text_color(rgba((text_muted() << 8) | 0x88)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .text_center()
                            .child(if not_configured {
                                t!("ai_panel.not_configured").to_string()
                            } else {
                                t!("ai_panel.placeholder").to_string()
                            }),
                    ),
            );
        }
        root = root
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(rgb(input_border_error()))
                        .child(err),
                )
            })
            .when_some(self.status.clone(), |el, status| {
                el.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(rgb(text_muted()))
                        .child(status),
                )
            })
            // --- Unified floating composer card ---
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px_2p5()
                    .pb_2p5()
                    .pt_1p5()
                    .child(
                        div()
                            .w_full()
                            .rounded(px(12.0))
                            .bg(rgb(command_bg()))
                            .border_1()
                            .border_color(composer_border)
                            .flex()
                            .flex_col()
                            // 1. Target host / pane chip row
                            .when_some(host_pill_el, |el, pill| {
                                el.child(
                                    div()
                                        .w_full()
                                        .px_2p5()
                                        .pt_2()
                                        .pb_0p5()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .child(pill),
                                )
                            })
                            // 1b. Attached / pasted local file badges
                            .when_some(attached_files_row, |el, row| el.child(row))
                            // 2. Queued messages + multi-line borderless textarea
                            .child(
                                div()
                                    .w_full()
                                    .px_2p5()
                                    .py_1()
                                    .min_h(px(46.0))
                                    .flex()
                                    .flex_col()
                                    .child(queue_rows)
                                    .child(input_el),
                            )
                            // 3. Bottom controls bar: Mode + Model (left) | Attach + Send/Stop (right)
                            .child(
                                div()
                                    .w_full()
                                    .px_2()
                                    .pb_2()
                                    .pt_0p5()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(mode_btn)
                                            .child(div().flex_1().min_w_0().child(combo)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(attach_btn)
                                            .child(action_btn),
                                    ),
                            ),
                    ),
            );
        root
    }
}

impl crate::views::panel::PanelPane for AiPanel {
    fn panel_id(&self) -> &'static str {
        "ai"
    }

    fn panel_icon(&self) -> &'static str {
        "icons/sparkles.svg"
    }

    fn panel_order(&self) -> u32 {
        50
    }
}

impl Drop for AiPanel {
    /// Agent tunnels ride this terminal's connection; when the panel goes
    /// away they must go too, or their accept loops would outlive the
    /// conversation and keep a port bound on the user's machine. The stop is
    /// a few aborts (plus one round trip for a remote forward), bounded, and
    /// only blocks when something is actually running.
    fn drop(&mut self) {
        for (_, manager) in self.tunnel_managers.drain() {
            if !manager.list().is_empty() {
                crabport_ssh::TOKIO.block_on(manager.stop_all());
            }
        }
    }
}

/// One row of the virtualized conversation list. Snapshotted from the
/// panel's messages once per frame: `List`'s render closure gets no access
/// to the view, so rows must be self-contained.
///
/// The `Tool` row deliberately carries the whole [`ToolCallState`] — the
/// snapshot must be self-contained, so the size warning is by design.
#[allow(clippy::large_enum_variant)]
enum MessageItem {
    User {
        content: SharedString,
    },
    /// The compacted-history marker: one dim block where the summarized turns
    /// used to be, clicked to show the summary text.
    Summary {
        message_ix: usize,
        text: SharedString,
        expanded: bool,
    },
    Assistant {
        /// Index into `AiPanel::messages` — the thinking toggle needs the
        /// message, not the list row (they differ once cards exist).
        message_ix: usize,
        reasoning: SharedString,
        content: SharedString,
        reasoning_expanded: bool,
    },
    /// One tool call awaiting the user's approval — or showing what they
    /// decided. Carries everything the card needs so the list's render
    /// closure (which cannot borrow the panel) stays self-contained.
    Tool {
        /// Index of the assistant turn that requested it (for the resolve
        /// callback).
        message_ix: usize,
        /// Index within that turn's calls.
        call_ix: usize,
        state: Rc<ToolCallState>,
        /// Directory the command would run in, when the shell reports one.
        cwd: Option<SharedString>,
        /// Target terminal badge (`#2 · root@db-1`) shown when the tab has
        /// multiple panes or when the model explicitly passed `terminal`.
        target_terminal: Option<SharedString>,
        /// The tunnel a tunnel_* call refers to, described at snapshot time
        /// (`#2 socks — active on 127.0.0.1:1080`). `None` for every other
        /// tool.
        tunnel: Option<String>,
    },
    Streaming {
        reasoning: SharedString,
        content: SharedString,
        streaming: bool,
    },
}

/// Process-wide cache of `/models` lists and advertised context windows fetched
/// per provider endpoint, shared between [`AiPanel`] and inline Blocks `/agent`
/// views so opening an agent block immediately shows available models.
#[derive(Default)]
struct SharedModelCatalog {
    models_by_provider: HashMap<String, Vec<String>>,
    model_windows: HashMap<String, usize>,
}

fn shared_model_catalog() -> &'static Mutex<SharedModelCatalog> {
    static CATALOG: OnceLock<Mutex<SharedModelCatalog>> = OnceLock::new();
    CATALOG.get_or_init(|| Mutex::new(SharedModelCatalog::default()))
}

pub(crate) fn cached_model_catalog() -> (HashMap<String, Vec<String>>, HashMap<String, usize>) {
    let guard = shared_model_catalog().lock();
    (
        guard.models_by_provider.clone(),
        guard.model_windows.clone(),
    )
}

pub(crate) fn record_model_catalog(
    provider_id: &str,
    ids: &[String],
    windows: &[(String, usize)],
) {
    let mut guard = shared_model_catalog().lock();
    guard
        .models_by_provider
        .insert(provider_id.to_string(), ids.to_vec());
    for (model_id, win) in windows {
        guard
            .model_windows
            .insert(format!("{provider_id}|{model_id}"), *win);
    }
}

/// Snapshot all terminal panes currently belonging to `session.tab_id`.
/// Must NOT be called while `CrabportApp` is mutably borrowed.
pub(crate) fn snapshot_tab_terminals(
    session: &AiSession,
    cx: &App,
) -> Vec<(u64, TerminalDescriptor, AgentTerminalHandles)> {
    let Some(app) = session.app.upgrade() else {
        return Vec::new();
    };
    let Some((active_pane, panes)) = app.read(cx).tab_terminal_views(session.tab_id) else {
        return Vec::new();
    };
    panes
        .into_iter()
        .map(|(pane_id, view)| {
            let (handles, label) = view.read_with(cx, |v, _| {
                let remote = v.remote_host();
                let label = if remote.is_empty() {
                    t!("terminal.local_label").to_string()
                } else {
                    remote.to_string()
                };
                (v.agent_handles(), label)
            });
            let desc = TerminalDescriptor {
                id: pane_id.to_string(),
                label,
                cwd: handles.cwd.clone(),
                is_active: pane_id == active_pane,
                allow_exec_capture: handles.session.allow_exec_capture(),
                allow_sftp: handles.session.allow_sftp(),
                allow_tunnels: handles.tunnel_source.is_some(),
            };
            (pane_id, desc, handles)
        })
        .collect()
}

/// Compact Markdown style shared between the right-hand AI panel and inline
/// Blocks `/agent` conversation blocks.
pub(crate) fn conversation_md_style(cx: &App) -> TextViewStyle {
    TextViewStyle {
        highlight_theme: cx.theme().highlight_theme.clone(),
        is_dark: true,
        paragraph_gap: rems(0.6),
        heading_base_font_size: px(CONVERSATION_TEXT_SIZE),
        heading_font_size: Some(Arc::new(|level: u8, base: Pixels| match level {
            1 => base * 1.3,
            2 => base * 1.2,
            3 => base * 1.12,
            4 => base * 1.06,
            _ => base,
        })),
        code_block: StyleRefinement::default().p_2().text_size(px(12.)),
        ..Default::default()
    }
}

/// Fresh id for a conversation's session header. Only needs to be unique
/// among a gateway's clients and stable for the conversation's lifetime, so
/// process id + start time in hex is plenty — no RNG or uuid dependency.
pub(crate) fn new_session_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("crabport-{:x}-{:x}", std::process::id(), nanos)
}

/// Label prefix for a provider in the combined model picker. OpenCode's
/// built-in gateways are one account serving two endpoints with different
/// model lists each, so they are labeled by endpoint (`Zen` / `Go`) rather
/// than by their full provider names; everything else uses its name,
/// falling back to the endpoint URL.
pub(crate) fn picker_prefix(entry: &config::AiProviderConfig) -> String {
    match entry.id.as_str() {
        config::OPENCODE_ZEN_PROVIDER_ID => "Zen".to_string(),
        config::OPENCODE_GO_PROVIDER_ID => "Go".to_string(),
        _ if entry.name.trim().is_empty() => entry.base_url.clone(),
        _ => entry.name.clone(),
    }
}

/// Render one row of the conversation list. `List` only calls this for rows
/// intersecting the viewport (plus overdraw), so a long conversation costs
/// the same as a short one; off-screen rows that were measured before are
/// simply re-emitted at their cached height.
#[allow(clippy::too_many_arguments)]
fn render_list_item(
    ix: usize,
    items: &[MessageItem],
    entity: &WeakEntity<AiPanel>,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Row padding lives here (the list itself is flush), so the scrollbar
    // hugs the panel edge.
    let row = div().w_full().px_2().py_1p5();
    match items.get(ix) {
        Some(MessageItem::User { content }) => row
            .child(user_bubble(
                content.clone(),
                format!("ai-user-{ix}"),
                md_style,
                window,
                cx,
            ))
            .into_any_element(),
        Some(MessageItem::Summary {
            message_ix,
            text,
            expanded,
        }) => row
            .child(summary_block(
                *message_ix,
                text.clone(),
                *expanded,
                entity,
                md_style,
                window,
                cx,
            ))
            .into_any_element(),
        Some(MessageItem::Assistant {
            message_ix,
            reasoning,
            content,
            reasoning_expanded,
        }) => row
            .child(assistant_block(
                *message_ix,
                reasoning.clone(),
                content.clone(),
                *reasoning_expanded,
                entity,
                md_style,
                window,
                cx,
            ))
            .into_any_element(),
        Some(MessageItem::Tool {
            message_ix,
            call_ix,
            state,
            cwd,
            target_terminal,
            tunnel,
        }) => row
            .child(tool_card(
                *message_ix,
                *call_ix,
                state.clone(),
                cwd.as_ref().map(SharedString::as_str),
                target_terminal.as_ref().map(SharedString::as_str),
                tunnel.as_deref(),
                entity,
                md_style,
                window,
                cx,
            ))
            .into_any_element(),
        Some(MessageItem::Streaming {
            reasoning,
            content,
            streaming,
        }) => row
            .child(streaming_block(
                format!("ai-panel-stream-{ix}"),
                reasoning.clone(),
                content.clone(),
                *streaming,
            ))
            .into_any_element(),
        None => row.into_any_element(),
    }
}

/// Callbacks wired into [`render_shared_tool_card`] by either [`AiPanel`] or
/// [`crate::views::terminal::block_agent::BlockAgentView`].
pub(crate) struct ToolCardCallbacks {
    pub(crate) on_toggle: Rc<dyn Fn(&mut App)>,
    pub(crate) on_allow: Rc<dyn Fn(&mut App)>,
    pub(crate) on_always_allow: Option<Rc<dyn Fn(&mut App)>>,
    pub(crate) on_deny: Rc<dyn Fn(&mut App)>,
    pub(crate) on_stop: Rc<dyn Fn(&mut App)>,
}

struct ToolArgsSummary {
    /// Primary verbatim monospace line (command, path, URL, JSON args, etc.).
    code: Option<String>,
    /// Whether the code block should offer a compact copy button (e.g. shell command).
    copyable: bool,
    /// Optional muted directory/context prefix rendered above the code line.
    meta: Option<String>,
    /// Optional muted secondary note (expected behavior / purpose / body).
    note: Option<String>,
}

fn summarize_tool_args(
    state: &ToolCallState,
    cwd: Option<&str>,
    tunnel: Option<&str>,
) -> Option<ToolArgsSummary> {
    let name = state.call.name.as_str();
    let kind = ToolKind::of(name);
    let is_execute = matches!(kind, ToolKind::ExecCapture | ToolKind::Run);

    if is_execute {
        let command = state.arg_str("command").unwrap_or("").trim().to_string();
        let expected = state.arg_str("expected").unwrap_or("").trim().to_string();
        let meta = cwd
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if command.is_empty() && meta.is_none() && expected.is_empty() {
            return None;
        }
        return Some(ToolArgsSummary {
            code: (!command.is_empty()).then_some(command),
            copyable: true,
            meta,
            note: (!expected.is_empty()).then_some(expected),
        });
    }

    let purpose = state.arg_str("purpose").unwrap_or("").trim().to_string();
    let mut code: Option<String> = None;
    let mut meta: Option<String> = None;
    let mut note: Option<String> = (!purpose.is_empty()).then_some(purpose);

    match kind {
        ToolKind::TerminalRead => {
            if name != "terminal_list" {
                let lines = state.arg_u64("lines").unwrap_or(200);
                code = Some(format!(r#"{{"lines":{lines}}}"#));
            }
        }
        ToolKind::Fetch => {
            let method = state
                .arg_str("method")
                .map(|m| m.to_uppercase())
                .unwrap_or_else(|| "GET".to_string());
            let url = state.arg_str("url").unwrap_or("").trim();
            if !url.is_empty() {
                code = Some(format!("{method} {url}"));
            }
            if let Some(proxy) = state.arg_str("proxy").filter(|s| !s.trim().is_empty()) {
                meta = Some(format!("{}: {proxy}", t!("ai_panel.tool_field_proxy")));
            }
            if let Some(expected) = state.arg_str("expected").filter(|s| !s.trim().is_empty()) {
                note = Some(expected.trim().to_string());
            } else if let Some(req_body) = state.arg_str("body").filter(|s| !s.trim().is_empty()) {
                let single: String = req_body.split_whitespace().collect::<Vec<_>>().join(" ");
                note = Some(single);
            }
        }
        ToolKind::LocalFs => {
            let path = state.arg_str("path").unwrap_or("").trim();
            if !path.is_empty() {
                code = Some(path.to_string());
            }
        }
        ToolKind::Tunnel => {
            if name == "tunnel_create" {
                let kind_arg = state.arg_str("kind").unwrap_or("dynamic");
                let bind = format!(
                    "{}:{}",
                    state.arg_str("bind_addr").unwrap_or("127.0.0.1"),
                    state.arg_u64("bind_port").unwrap_or(0)
                );
                let line = if kind_arg != "dynamic" {
                    format!(
                        "{kind_arg}  {bind} → {}:{}",
                        state.arg_str("target_host").unwrap_or("?"),
                        state.arg_u64("target_port").unwrap_or(0)
                    )
                } else {
                    format!("dynamic  {bind}")
                };
                code = Some(line);
                if let Some(expected) = state.arg_str("expected").filter(|s| !s.trim().is_empty()) {
                    note = Some(expected.trim().to_string());
                }
            } else if let Some(t_desc) = tunnel.filter(|s| !s.trim().is_empty()) {
                code = Some(t_desc.to_string());
            }
        }
        ToolKind::Sftp => {
            let line = match name {
                "sftp_list" => state.arg_str("path").unwrap_or("").trim().to_string(),
                "sftp_download" => format!(
                    "{} → {}",
                    state.arg_str("remote_path").unwrap_or(""),
                    state.arg_str("local_path").unwrap_or("")
                ),
                _ => format!(
                    "{} → {}",
                    state.arg_str("local_path").unwrap_or(""),
                    state.arg_str("remote_path").unwrap_or("")
                ),
            };
            if !line.trim().is_empty() {
                code = Some(line);
            }
        }
        ToolKind::Unknown => {
            let raw = state.call.arguments.trim();
            if !raw.is_empty() && raw != "{}" {
                code = Some(raw.to_string());
            }
        }
        ToolKind::ExecCapture | ToolKind::Run => {}
    }

    if code.is_none() && meta.is_none() && note.is_none() {
        None
    } else {
        Some(ToolArgsSummary {
            code,
            copyable: false,
            meta,
            note,
        })
    }
}

/// Extract a compact single-line preview of a settled tool's output for the
/// collapsed Motty-style `> Show output  <preview>` footer row.
pub(crate) fn tool_output_preview(state: &ToolCallState) -> Option<String> {
    if let Some(table) = &state.table
        && !table.rows.is_empty()
    {
        let first = table.rows[0].join(" · ");
        let preview = if table.rows.len() > 1 {
            format!("{} ({} rows)", first.trim(), table.rows.len())
        } else {
            first.trim().to_string()
        };
        if !preview.is_empty() {
            return Some(preview);
        }
    }
    let result = state.result.as_deref()?;
    let line = result
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Unified, calm Motty-style tool call card shared by [`AiPanel`] and
/// [`crate::views::terminal::block_agent::BlockAgentView`].
///
/// Uses restrained dark neutral surfaces with hairline borders, semantic muted
/// tool icons, a recessed inner monospace arguments strip (omitted when the
/// tool takes no arguments), and a compact footer for either inline approval
/// actions or a collapsible `> Show output <preview>` row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_shared_tool_card(
    id_prefix: String,
    state: Rc<ToolCallState>,
    cwd: Option<&str>,
    target_terminal: Option<&str>,
    tunnel: Option<&str>,
    md_style: &TextViewStyle,
    callbacks: ToolCardCallbacks,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let name = state.call.name.clone();
    let kind = ToolKind::of(&name);
    let title = tool_title(&name);
    let icon_path = tool_icon(&name);

    let elapsed: Option<String> = if state.running {
        state
            .started_at
            .map(|started| format_elapsed(started.elapsed()))
    } else {
        state
            .ran_for
            .filter(|ran| *ran >= Duration::from_secs(1))
            .map(format_elapsed)
    };

    let settled = !state.running && state.decision != ToolDecision::Pending;
    let has_table = state.table.as_ref().is_some_and(|t| !t.rows.is_empty());
    let has_text_result = state
        .result
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    let has_output = has_table || has_text_result;
    let collapsible = settled && has_output;
    let output_expanded = state.expanded && collapsible;

    // Pure neutral luminance elevation (色阶): Tool card sits at Step 3
    // (`surface_hover`) floating cleanly above the Agent block (`command_bg`),
    // with Step 0 (`input_bg`) recessed args & tool output wells inside.
    let card_border = if state.decision == ToolDecision::Pending {
        rgba((input_border_hover() << 8) | 0xFF)
    } else {
        rgba((border() << 8) | 0xDD)
    };
    let card_bg: Hsla = rgb(surface_hover()).into();
    let header_bg: Hsla = rgba((surface_active() << 8) | 0x80).into();

    // --- Tier 1: Compact Header (semantic icon + neutral title + calm status) ---
    let status_el: AnyElement = if state.running {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .child(loading_spinner(
                ElementId::Name(format!("{id_prefix}-loader").into()),
                12.0,
                input_border_focused(),
            ))
            .when_some(elapsed.clone(), |el, label| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .font_family(TerminalView::mono_font_family())
                        .text_color(rgb(text_muted()))
                        .child(label),
                )
            })
            .child(crate::components::progress::shimmer_text(
                ElementId::Name(format!("{id_prefix}-running-shimmer").into()),
                t!("ai_panel.tool_exec_running").to_string(),
                px(11.0),
                text_muted(),
                text_primary(),
            ))
            .into_any_element()
    } else {
        match state.decision {
            ToolDecision::Pending => {
                let amber = rgba((term_yellow() << 8) | 0xCC);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(div().size(px(6.0)).rounded_full().bg(amber))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(amber)
                            .child(t!("terminal.blocks_agent_needs_approval").to_string()),
                    )
                    .into_any_element()
            }
            ToolDecision::Allowed => {
                let (icon, color, label) = if state.cancelled {
                    (
                        "icons/circle-x.svg",
                        rgba((text_muted() << 8) | 0xDD),
                        t!("ai_panel.tool_status_stopped").to_string(),
                    )
                } else if state.timed_out {
                    (
                        "icons/circle-alert.svg",
                        rgba((term_yellow() << 8) | 0xCC),
                        format!("{}s", EXEC_CAPTURE_TIMEOUT.as_secs()),
                    )
                } else if let Some(code) = state.exit_code.filter(|c| *c != 0) {
                    (
                        "icons/circle-x.svg",
                        rgba((term_red() << 8) | 0xCC),
                        t!("ai_panel.tool_exit_code", code = code.to_string()).to_string(),
                    )
                } else {
                    (
                        "icons/circle-check.svg",
                        rgba((term_green() << 8) | 0xCC),
                        t!("ai_panel.tool_done").to_string(),
                    )
                };
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .when_some(elapsed.clone(), |el, dur_label| {
                        el.child(
                            div()
                                .text_size(px(11.0))
                                .font_family(TerminalView::mono_font_family())
                                .text_color(rgba((text_muted() << 8) | 0xBB))
                                .child(dur_label),
                        )
                    })
                    .child(svg().path(icon).size(px(12.5)).text_color(color))
                    .child(div().text_size(px(11.5)).text_color(color).child(label))
                    .into_any_element()
            }
            ToolDecision::Denied => {
                let red = rgba((term_red() << 8) | 0xBB);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(svg().path("icons/circle-x.svg").size(px(12.5)).text_color(red))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(red)
                            .child(t!("ai_panel.tool_status_denied").to_string()),
                    )
                    .into_any_element()
            }
            ToolDecision::Unavailable => {
                let muted = rgba((text_muted() << 8) | 0xDD);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        svg()
                            .path("icons/circle-alert.svg")
                            .size(px(12.5))
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(muted)
                            .child(t!("ai_panel.tool_status_unavailable").to_string()),
                    )
                    .into_any_element()
            }
        }
    };

    let on_toggle_hdr = callbacks.on_toggle.clone();
    let hdr_id = ElementId::Name(format!("{id_prefix}-hdr").into());
    let header_hover_bg: Hsla = rgb(surface_active()).into();
    let header_base = div()
        .id(hdr_id.clone())
        .w_full()
        .px_2p5()
        .py_1p5()
        .bg(header_bg)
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
                .gap_1p5()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(
                    svg()
                        .path(icon_path)
                        .size(px(13.0))
                        .flex_shrink_0()
                        .text_color(rgb(text_muted())),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(text_primary()))
                        .truncate()
                        .child(title),
                )
                .when_some(target_terminal, |el, target_label| {
                    el.child(
                        div()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(RADIUS_SM)
                            .bg(rgba((bg_base() << 8) | 0xCC))
                            .border_1()
                            .border_color(rgba((border() << 8) | 0x70))
                            .font_family(TerminalView::mono_font_family())
                            .text_size(px(10.5))
                            .text_color(rgb(text_muted()))
                            .truncate()
                            .child(target_label.to_string()),
                    )
                }),
        )
        .child(div().flex_shrink_0().child(status_el));

    let header: AnyElement = if collapsible {
        header_base
            .cursor_pointer()
            .with_transition(hdr_id)
            .on_click(move |_e, _w, cx| {
                cx.stop_propagation();
                on_toggle_hdr(cx);
            })
            .transition_on_hover(
                duration_fast(),
                EASE_STANDARD,
                move |hovered, el| {
                    if *hovered {
                        el.bg(header_hover_bg)
                    } else {
                        el.bg(header_bg)
                    }
                },
            )
            .into_any_element()
    } else {
        header_base.into_any_element()
    };

    // --- Tier 2: Recessed Dark Arguments / Command Strip (only when non-empty) ---
    let args_summary = summarize_tool_args(&state, cwd, tunnel);
    let args_section: Option<AnyElement> =
        if args_summary.is_some() || state.args.is_none() || state.cancelled || state.timed_out {
            let mut col = div()
                .w_full()
                .px_2p5()
                .pt_2()
                .pb_2()
                .border_t_1()
                .border_color(rgba((border() << 8) | 0x99))
                .flex()
                .flex_col()
                .gap_1();
            if let Some(summary) = args_summary {
                if let Some(meta) = summary.meta {
                    col = col.child(
                        div()
                            .font_family(TerminalView::mono_font_family())
                            .text_size(px(10.5))
                            .text_color(rgb(text_muted()))
                            .truncate()
                            .child(meta),
                    );
                }
                if let Some(code_str) = summary.code {
                    let copy_text = code_str.clone();
                    col = col.child(
                        div()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(RADIUS_SM)
                            .bg(rgb(input_bg()))
                            .border_1()
                            .border_color(rgba((border() << 8) | 0xAA))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div().flex_1().min_w_0().child(
                                    SelectableText::new(
                                        ElementId::Name(format!("{id_prefix}-arg-code").into()),
                                        code_str,
                                    )
                                    .size(px(11.5))
                                    .color(text_primary())
                                    .monospace(true),
                                ),
                            )
                            .when(summary.copyable, |el| {
                                el.child(
                                    Button::new(ElementId::Name(
                                        format!("{id_prefix}-copy").into(),
                                    ))
                                    .ghost()
                                    .icon("icons/copy.svg")
                                    .icon_color(text_muted())
                                    .flex_shrink_0()
                                    .size_5()
                                    .centered(true)
                                    .on_click(move |_e, _w, cx| {
                                        cx.stop_propagation();
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_text.clone(),
                                        ));
                                    }),
                                )
                            }),
                    );
                }
                if let Some(note) = summary.note {
                    col = col.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(text_muted()))
                            .child(note),
                    );
                }
            }
            if state.args.is_none() {
                col = col.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(input_border_error()))
                        .child(t!("ai_panel.tool_bad_args").to_string()),
                );
            }
            if state.cancelled {
                let caption = match kind {
                    ToolKind::ExecCapture => t!("ai_panel.tool_capture_cancelled").to_string(),
                    _ => t!("ai_panel.tool_run_cancelled").to_string(),
                };
                col = col.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(text_muted()))
                        .child(caption),
                );
            } else if state.timed_out {
                col = col.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgba((term_yellow() << 8) | 0xCC))
                        .child(
                            t!(
                                "ai_panel.tool_capture_timed_out",
                                secs = EXEC_CAPTURE_TIMEOUT.as_secs()
                            )
                            .to_string(),
                        ),
                );
            }
            Some(col.into_any_element())
        } else {
            None
        };

    // --- Tier 3: Compact Footer (Approval Actions / Running Stop / Collapsible Output) ---
    let footer: Option<AnyElement> = if state.decision == ToolDecision::Pending {
        let on_deny = callbacks.on_deny;
        let on_allow = callbacks.on_allow;
        let on_always = callbacks.on_always_allow;
        Some(
            div()
                .w_full()
                .px_2p5()
                .py_1p5()
                .border_t_1()
                .border_color(rgba((border() << 8) | 0x55))
                .bg(rgba((bg_base() << 8) | 0x45))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap_1p5()
                .child(
                    Button::new(ElementId::Name(format!("{id_prefix}-deny").into()))
                        .ghost()
                        .child(t!("ai_panel.tool_deny").to_string())
                        .w_auto()
                        .h(px(24.0))
                        .px_2p5()
                        .text_xs()
                        .centered(true)
                        .on_click(move |_e, _w, cx| {
                            cx.stop_propagation();
                            on_deny(cx);
                        }),
                )
                .when_some(on_always, |el, cb| {
                    el.child(
                        Button::new(ElementId::Name(format!("{id_prefix}-always").into()))
                            .child(t!("terminal.blocks_agent_always_allow").to_string())
                            .w_auto()
                            .h(px(24.0))
                            .px_2p5()
                            .text_xs()
                            .centered(true)
                            .on_click(move |_e, _w, cx| {
                                cx.stop_propagation();
                                cb(cx);
                            }),
                    )
                })
                .child(
                    Button::new(ElementId::Name(format!("{id_prefix}-allow").into()))
                        .primary()
                        .child(t!("ai_panel.tool_allow").to_string())
                        .w_auto()
                        .h(px(24.0))
                        .px_2p5()
                        .text_xs()
                        .centered(true)
                        .on_click(move |_e, _w, cx| {
                            cx.stop_propagation();
                            on_allow(cx);
                        }),
                )
                .into_any_element(),
        )
    } else if state.running {
        let on_stop = callbacks.on_stop;
        let red = term_red();
        Some(
            div()
                .w_full()
                .px_2p5()
                .py_1p5()
                .border_t_1()
                .border_color(rgba((border() << 8) | 0x45))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .child(
                    Button::new(ElementId::Name(format!("{id_prefix}-stop").into()))
                        .icon("icons/square.svg")
                        .icon_color(red)
                        .bg((red << 8) | 0x22)
                        .bg_hover((red << 8) | 0x38)
                        .bg_selected((red << 8) | 0x4D)
                        .border_color((red << 8) | 0x66)
                        .size_6()
                        .centered(true)
                        .on_click(move |_e, _w, cx| {
                            cx.stop_propagation();
                            on_stop(cx);
                        }),
                )
                .into_any_element(),
        )
    } else if has_output {
        let preview = tool_output_preview(&state);
        let on_toggle = callbacks.on_toggle;
        let toggle_label = if output_expanded {
            t!("ai_panel.tool_hide_output").to_string()
        } else {
            t!("ai_panel.tool_show_output").to_string()
        };

        let out_presence = Presence::new(
            ElementId::Name(format!("{id_prefix}-out-presence").into()),
            output_expanded,
            duration_moderate(),
            EASE_FLUID,
        )
        .sample(window, cx);
        let out_p = out_presence.progress.clamp(0.0, 1.0);
        let toggle_id = ElementId::Name(format!("{id_prefix}-out-toggle").into());
        let toggle_rest_bg: Hsla = rgba((command_bg() << 8) | 0xAA).into();
        let toggle_hover_bg: Hsla = rgba((surface_active() << 8) | 0x88).into();
        let preview_opacity = (1.0 - out_p * 1.4).clamp(0.0, 1.0);

        let toggle_row = div()
            .id(toggle_id.clone())
            .w_full()
            .px_2p5()
            .py_1p5()
            .border_t_1()
            .border_color(rgba((border() << 8) | 0x99))
            .bg(toggle_rest_bg)
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .with_transition(toggle_id)
            .on_click(move |_e, _w, cx| {
                cx.stop_propagation();
                on_toggle(cx);
            })
            .transition_on_hover(
                duration_fast(),
                EASE_STANDARD,
                move |hovered, el| {
                    if *hovered {
                        el.bg(toggle_hover_bg)
                    } else {
                        el.bg(toggle_rest_bg)
                    }
                },
            )
            .child(
                svg()
                    .path("icons/chevron-right.svg")
                    .size(px(10.5))
                    .flex_shrink_0()
                    .text_color(rgb(text_muted()))
                    .with_transformation(Transformation::rotate(radians(
                        out_p * std::f32::consts::FRAC_PI_2,
                    ))),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .text_color(rgb(text_muted()))
                    .child(toggle_label),
            )
            .when(preview_opacity > 0.01, |el| {
                el.when_some(preview, |el, snippet| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .opacity(preview_opacity)
                            .font_family(TerminalView::mono_font_family())
                            .text_size(px(11.0))
                            .text_color(rgba((text_muted() << 8) | 0xB8))
                            .child(snippet),
                    )
                })
            });

        let expanded_body: Option<AnyElement> = out_presence.is_mounted().then(|| {
            let result = state.result.clone().unwrap_or_default();
            let est_lines = state
                .table
                .as_ref()
                .map(|t| t.rows.len().min(TOOL_TABLE_MAX_ROWS) + 2)
                .unwrap_or_else(|| result.lines().count().max(1));
            let est_h = (est_lines as f32 * 18.0 + 36.0).clamp(48.0, 420.0);

            let inner: AnyElement = match &state.table {
                Some(table) if !table.rows.is_empty() => {
                    tool_result_table(table, format!("{id_prefix}-tbl"))
                }
                _ => {
                    let is_err = state.decision != ToolDecision::Allowed
                        || state.exit_code.is_some_and(|c| c != 0);
                    let border_col = if is_err {
                        rgba((term_red() << 8) | 0x66)
                    } else {
                        rgba((border() << 8) | 0xAA)
                    };
                    div()
                        .w_full()
                        .rounded(RADIUS_SM)
                        .bg(rgb(input_bg()))
                        .border_1()
                        .border_color(border_col)
                        .px_2p5()
                        .py_1p5()
                        .text_size(px(12.0))
                        .child(
                            TextView::markdown(
                                ElementId::Name(format!("{id_prefix}-res").into()),
                                {
                                    let fence = code_fence(&result);
                                    format!("{fence}\n{}\n{fence}", result.trim())
                                },
                            )
                            .selectable(true)
                            .h_auto()
                            .style(md_style.clone()),
                        )
                        .into_any_element()
                }
            };
            let body_box = div()
                .w_full()
                .bg(rgba((command_bg() << 8) | 0xAA))
                .px_2p5()
                .pb_2()
                .child(inner);
            if out_p >= 0.999 {
                body_box.into_any_element()
            } else {
                div()
                    .w_full()
                    .max_h(px(est_h * out_p))
                    .overflow_hidden()
                    .opacity(out_p)
                    .child(
                        div()
                            .relative()
                            .top(px((1.0 - out_p) * -4.0))
                            .child(body_box),
                    )
                    .into_any_element()
            }
        });

        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .child(toggle_row)
                .when_some(expanded_body, |el, body| el.child(body))
                .into_any_element(),
        )
    } else {
        None
    };

    div()
        .w_full()
        .rounded(RADIUS_MD)
        .border_1()
        .border_color(card_border)
        .bg(card_bg)
        .overflow_hidden()
        .flex()
        .flex_col()
        .text_size(px(CONVERSATION_TEXT_SIZE))
        .child(header)
        .when_some(args_section, |el, args| el.child(args))
        .when_some(footer, |el, foot| el.child(foot))
        .into_any_element()
}

/// The authorization card for one tool call inside [`AiPanel`].
#[allow(clippy::too_many_arguments)]
fn tool_card(
    message_ix: usize,
    call_ix: usize,
    state: Rc<ToolCallState>,
    cwd: Option<&str>,
    target_terminal: Option<&str>,
    tunnel: Option<&str>,
    entity: &WeakEntity<AiPanel>,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let e_toggle = entity.clone();
    let e_allow = entity.clone();
    let e_always = entity.clone();
    let e_deny = entity.clone();
    let e_stop = entity.clone();
    render_shared_tool_card(
        format!("ai-tool-{message_ix}-{call_ix}"),
        state,
        cwd,
        target_terminal,
        tunnel,
        md_style,
        ToolCardCallbacks {
            on_toggle: Rc::new(move |cx| {
                let _ = e_toggle.update(cx, |panel, cx| {
                    panel.toggle_tool_card(message_ix, call_ix, cx)
                });
            }),
            on_allow: Rc::new(move |cx| {
                let _ = e_allow.update(cx, |panel, cx| {
                    panel.resolve_tool(message_ix, call_ix, true, false, cx)
                });
            }),
            on_always_allow: Some(Rc::new(move |cx| {
                let _ = e_always.update(cx, |panel, cx| {
                    panel.resolve_tool(message_ix, call_ix, true, true, cx)
                });
            })),
            on_deny: Rc::new(move |cx| {
                let _ = e_deny.update(cx, |panel, cx| {
                    panel.resolve_tool(message_ix, call_ix, false, false, cx)
                });
            }),
            on_stop: Rc::new(move |cx| {
                let _ = e_stop.update(cx, |panel, cx| {
                    panel.stop_tool_call(message_ix, call_ix, cx)
                });
            }),
        },
        window,
        cx,
    )
}

/// Modern 3×3 neural-matrix progress glyph shared by the streaming tail,
/// running tool cards, and Blocks mode running pills.
pub(crate) fn loading_spinner(id: impl Into<ElementId>, size: f32, color: u32) -> AnyElement {
    crate::components::progress::neural_matrix_loader(id, size, color)
}

/// Elapsed-time label for a running/settled tool card: `3.2s`, `1m 05s`.
pub(crate) fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f32();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else {
        format!("{}m{:02}s", secs as u64 / 60, (secs % 60.0) as u64)
    }
}

/// Interactive selectable & copyable plain-text element (drag, double-click
/// word, triple-click line, `Cmd/Ctrl+C` copy, `Cmd/Ctrl+A` select-all).
/// Used for all non-Markdown Agent output (live streaming text, tool commands,
/// tool card fields, table cells, errors, and status notices) so 100% of Agent
/// output can be selected and copied.
#[derive(IntoElement)]
pub(crate) struct SelectableText {
    id: ElementId,
    text: SharedString,
    color: u32,
    size: Pixels,
    monospace: bool,
}

impl SelectableText {
    pub(crate) fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            color: text_primary(),
            size: px(CONVERSATION_TEXT_SIZE),
            monospace: false,
        }
    }

    pub(crate) fn color(mut self, color: u32) -> Self {
        self.color = color;
        self
    }

    pub(crate) fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub(crate) fn monospace(mut self, monospace: bool) -> Self {
        self.monospace = monospace;
        self
    }
}

struct SelectableTextState {
    anchor: usize,
    head: usize,
    dragging: bool,
    focus_handle: FocusHandle,
}

impl SelectableTextState {
    fn range(&self, len: usize) -> std::ops::Range<usize> {
        let a = self.anchor.min(len);
        let b = self.head.min(len);
        if a <= b { a..b } else { b..a }
    }

    fn is_empty(&self, len: usize) -> bool {
        let r = self.range(len);
        r.start >= r.end
    }
}

fn plain_word_bounds_at(text: &str, idx: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let mut snapped = idx.min(text.len());
    while snapped > 0 && !text.is_char_boundary(snapped) {
        snapped -= 1;
    }
    let is_word = |c: char| !c.is_whitespace();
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

fn plain_line_bounds_at(text: &str, idx: usize) -> (usize, usize) {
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

struct SelectableTextEl {
    text: SharedString,
    styled: StyledText,
    state: Entity<SelectableTextState>,
    dragging: bool,
    view_id: EntityId,
}

impl Element for SelectableTextEl {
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
        let state_down = self.state.clone();
        let hitbox_down = hitbox.clone();
        let layout_down = layout.clone();
        let view_id = self.view_id;
        let live_drag = Rc::new(Cell::new(self.dragging));
        let live_drag_down = live_drag.clone();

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
                .min(text.len());
            let (anchor, head, dragging) = match event.click_count {
                2 => {
                    let (a, b) = plain_word_bounds_at(text.as_ref(), idx);
                    (a, b, false)
                }
                3.. => {
                    let (a, b) = plain_line_bounds_at(text.as_ref(), idx);
                    (a, b, false)
                }
                _ => (idx, idx, true),
            };
            live_drag_down.set(dragging);
            let fh = state_down.update(cx, |s, _| {
                s.anchor = anchor;
                s.head = head;
                s.dragging = dragging;
                s.focus_handle.clone()
            });
            window.focus(&fh, cx);
            cx.notify(view_id);
            cx.stop_propagation();
        });

        let text_len = self.text.len();
        let state_move = self.state.clone();
        let layout_move = layout;
        let live_drag_move = live_drag.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || !live_drag_move.get() {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) && !event.dragging() {
                live_drag_move.set(false);
                let changed = state_move.update(cx, |s, _| {
                    if s.dragging {
                        s.dragging = false;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    cx.notify(view_id);
                }
                return;
            }
            let idx = layout_move
                .index_for_position(event.position)
                .unwrap_or_else(|i| i)
                .min(text_len);
            let changed = state_move.update(cx, |s, _| {
                if s.dragging && s.head != idx {
                    s.head = idx;
                    true
                } else {
                    false
                }
            });
            if changed {
                cx.notify(view_id);
            }
        });

        let state_up = self.state.clone();
        let live_drag_up = live_drag;
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !live_drag_up.get()
            {
                return;
            }
            live_drag_up.set(false);
            let changed = state_up.update(cx, |s, _| {
                if s.dragging {
                    s.dragging = false;
                    true
                } else {
                    false
                }
            });
            if changed {
                cx.notify(view_id);
            }
        });
    }
}

impl RenderOnce for SelectableText {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state_key = ElementId::NamedChild(self.id.clone().into(), "__sel_txt".into());
        let state = window.use_keyed_state(state_key, cx, |_w, cx| SelectableTextState {
            anchor: 0,
            head: 0,
            dragging: false,
            focus_handle: cx.focus_handle(),
        });
        let view_id = window.current_view();
        let text_len = self.text.len();
        let (sel_range, dragging, focus_handle) = {
            let s = state.read(cx);
            let r = s.range(text_len);
            let sel = (r.start < r.end).then_some(r);
            (sel, s.dragging, s.focus_handle.clone())
        };

        let mut styled = StyledText::new(self.text.clone());
        if let Some(range) = sel_range {
            let sel_bg: Hsla = rgba((input_border_focused() << 8) | 0x78).into();
            styled = styled.with_highlights(vec![(
                range,
                HighlightStyle {
                    background_color: Some(sel_bg),
                    ..Default::default()
                },
            )]);
        }

        let inner = SelectableTextEl {
            text: self.text.clone(),
            styled,
            state: state.clone(),
            dragging,
            view_id,
        };

        let text_for_key = self.text;
        let state_for_key = state.clone();
        let state_for_out = state;

        let mut wrap = div()
            .id(self.id)
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_size(self.size)
            .text_color(rgb(self.color))
            .track_focus(&focus_handle)
            .on_mouse_down_out(move |_e, _w, cx| {
                let changed = state_for_out.update(cx, |s, _| {
                    if s.anchor != 0 || s.head != 0 || s.dragging {
                        s.anchor = 0;
                        s.head = 0;
                        s.dragging = false;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    cx.notify(view_id);
                }
            })
            .on_key_down(move |event: &KeyDownEvent, _window, cx| {
                let m = &event.keystroke.modifiers;
                let primary = if cfg!(target_os = "macos") {
                    m.platform && !m.control && !m.alt && !m.shift
                } else {
                    m.control && !m.platform && !m.alt && !m.shift
                };
                if primary && event.keystroke.key.as_str() == "c" {
                    let range = state_for_key.read(cx).range(text_for_key.len());
                    if range.start < range.end
                        && let Some(slice) = text_for_key.as_ref().get(range)
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(slice.to_string()));
                        cx.stop_propagation();
                    }
                } else if primary && event.keystroke.key.as_str() == "a" {
                    let len = text_for_key.len();
                    state_for_key.update(cx, |s, _| {
                        s.anchor = 0;
                        s.head = len;
                        s.dragging = false;
                    });
                    cx.notify(view_id);
                    cx.stop_propagation();
                } else if !m.control
                    && !m.alt
                    && !m.platform
                    && !m.shift
                    && event.keystroke.key.as_str() == "escape"
                    && !state_for_key.read(cx).is_empty(text_for_key.len())
                {
                    state_for_key.update(cx, |s, _| {
                        s.anchor = 0;
                        s.head = 0;
                        s.dragging = false;
                    });
                    cx.notify(view_id);
                    cx.stop_propagation();
                }
            })
            .child(inner);
        if self.monospace {
            wrap = wrap.font_family(TerminalView::mono_font_family());
        }
        wrap
    }
}

/// How many rows of a result table the card shows before the "…more" note —
/// the card sits inside a scrollable list; five hundred rows would push
/// everything else out of the viewport.
const TOOL_TABLE_MAX_ROWS: usize = 60;

/// A native table for a list-style tool result. Header row muted; cells in
/// the mono face (ids, paths and addresses are what these tables carry);
/// overflowing rows collapse into a muted "…more" note.
pub(crate) fn tool_result_table(table: &ToolTable, base_id: String) -> AnyElement {
    let mut body = div().flex().flex_col().gap_1().w_full().child(
        div()
            .flex()
            .flex_row()
            .gap_2()
            .pb_1()
            .border_b_1()
            .border_color(rgb(border()))
            .children(table.headers.iter().map(|header| {
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(text_muted()))
                    .child(header.clone())
            })),
    );
    for (ix, row) in table.rows.iter().take(TOOL_TABLE_MAX_ROWS).enumerate() {
        body = body.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .id(ElementId::Name(format!("{base_id}-row-{ix}").into()))
                .children(row.iter().enumerate().map(|(col_ix, cell)| {
                    div().flex_1().min_w_0().overflow_hidden().child(
                        SelectableText::new(
                            ElementId::Name(format!("{base_id}-cell-{ix}-{col_ix}").into()),
                            cell.clone(),
                        )
                        .size(px(12.0))
                        .color(text_primary())
                        .monospace(true),
                    )
                })),
        );
    }
    let more = table.rows.len().saturating_sub(TOOL_TABLE_MAX_ROWS);
    if more > 0 {
        body = body.child(
            div()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(t!("ai_panel.table_more", more = more.to_string()).to_string()),
        );
    }
    div()
        .w_full()
        .rounded(RADIUS_SM)
        .border_1()
        .border_color(rgba((border() << 8) | 0x66))
        .bg(rgb(bg_base()))
        .p_2()
        .child(body)
        .into_any_element()
}

/// Fence long enough to survive the output itself containing backticks: a
/// fence closes only on a run at least as long as it is, so one backtick
/// longer than the longest run inside the text is always safe. Without this
/// a command that prints ``` would cut the card's code block short.
pub(crate) fn code_fence(text: &str) -> String {
    let mut longest = 0usize;
    let mut current = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

/// Zed-style assistant turn: the thinking section (when present) sits above
/// the answer, both rendered as their own selectable Markdown views.
#[allow(clippy::too_many_arguments)]
fn assistant_block(
    ix: usize,
    reasoning: SharedString,
    content: SharedString,
    expanded: bool,
    entity: &WeakEntity<AiPanel>,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let mut col = div().flex().flex_col().gap_2().w_full();
    if !reasoning.trim().is_empty() {
        col = col.child(thinking_section(
            ix, reasoning, expanded, entity, md_style, window, cx,
        ));
    }
    if !content.trim().is_empty() {
        let (file_badges, _) = parse_local_file_links(content.as_ref());
        col = col.child(
            div().w_full().text_size(px(CONVERSATION_TEXT_SIZE)).child(
                TextView::markdown(
                    ElementId::Name(format!("ai-assistant-{ix}").into()),
                    content,
                )
                .selectable(true)
                .h_auto()
                .style(md_style.clone()),
            ),
        );
        if !file_badges.is_empty() {
            col = col.child(render_file_badge_strip(
                &format!("ai-asst-file-{ix}"),
                &file_badges,
            ));
        }
    }
    col.into_any_element()
}

/// Shared animated disclosure row (used by Thinking and Context Summary in
/// both [`AiPanel`] and [`crate::views::terminal::block_agent::BlockAgentView`]):
/// smooth hover pill tint, rotating chevron, and fluid expand/collapse reveal.
#[allow(clippy::too_many_arguments)]
pub(crate) fn animated_disclosure(
    id_prefix: String,
    icon_path: &'static str,
    title: String,
    body_text: SharedString,
    expanded: bool,
    on_toggle: impl Fn(&mut App) + 'static,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let presence = Presence::new(
        ElementId::Name(format!("{id_prefix}-presence").into()),
        expanded,
        duration_moderate(),
        EASE_FLUID,
    )
    .sample(window, cx);
    let p = presence.progress.clamp(0.0, 1.0);

    let hdr_id = ElementId::Name(format!("{id_prefix}-hdr").into());
    let rest_bg: Hsla = rgba((surface_hover() << 8) | 0x00).into();
    let hover_bg: Hsla = rgba((surface_hover() << 8) | 0xB8).into();

    let header = div()
        .id(hdr_id.clone())
        .w_full()
        .px_1p5()
        .py_0p5()
        .mx(px(-6.0))
        .rounded(RADIUS_SM)
        .bg(rest_bg)
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .cursor_pointer()
        .with_transition(hdr_id)
        .on_click(move |_event, _window, cx| {
            cx.stop_propagation();
            on_toggle(cx);
        })
        .transition_on_hover(
            duration_fast(),
            EASE_STANDARD,
            move |hovered, el| {
                if *hovered {
                    el.bg(hover_bg)
                } else {
                    el.bg(rest_bg)
                }
            },
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    svg()
                        .path(icon_path)
                        .size(px(12.0))
                        .text_color(rgb(text_muted())),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(text_muted()))
                        .child(title),
                ),
        )
        .child(
            svg()
                .path("icons/chevron-down.svg")
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(rgba((text_muted() << 8) | 0xCC))
                .with_transformation(Transformation::rotate(radians(p * std::f32::consts::PI))),
        );

    let mut col = div().flex().flex_col().w_full().child(header);
    if presence.is_mounted() {
        let est_lines = body_text.lines().count().max(1);
        let est_h = (est_lines as f32 * 18.0 + 32.0).clamp(40.0, 360.0);
        let body = thinking_body(body_text, format!("{id_prefix}-body"), md_style, window, cx);
        if p >= 0.999 {
            col = col.child(body);
        } else {
            col = col.child(
                div()
                    .w_full()
                    .max_h(px(est_h * p))
                    .overflow_hidden()
                    .opacity(p)
                    .child(div().relative().top(px((1.0 - p) * -4.0)).child(body)),
            );
        }
    }
    col.into_any_element()
}

/// Thinking disclosure, matching Zed's thinking block: the whole header row
/// is the click target with smooth hover, rotating chevron, and fluid expand.
#[allow(clippy::too_many_arguments)]
fn thinking_section(
    ix: usize,
    reasoning: SharedString,
    expanded: bool,
    entity: &WeakEntity<AiPanel>,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let entity = entity.clone();
    animated_disclosure(
        format!("ai-think-{ix}"),
        "icons/sparkles.svg",
        t!("ai_panel.thinking").to_string(),
        reasoning,
        expanded,
        move |cx| {
            let _ = entity.update(cx, |panel, cx| panel.toggle_thinking(ix, cx));
        },
        md_style,
        window,
        cx,
    )
}

/// The compacted-history marker: a dim one-liner where the summarized turns
/// used to be. The whole header row is the click target (same affordance as
/// the thinking block) with smooth hover and fluid expand/collapse.
fn summary_block(
    ix: usize,
    text: SharedString,
    expanded: bool,
    entity: &WeakEntity<AiPanel>,
    md_style: &TextViewStyle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let h = entity.clone();
    animated_disclosure(
        format!("ai-summary-{ix}"),
        "icons/history.svg",
        t!("ai_panel.context_summary").to_string(),
        text,
        expanded,
        move |cx| {
            let _ = h.update(cx, |panel, cx| panel.toggle_summary(ix, cx));
        },
        md_style,
        window,
        cx,
    )
}

/// Calm user bubble inspired by Motty: compact right-indented elevated slate
/// surface (`surface_active`) with a subtle hairline border so user turns read
/// distinctly above both the canvas and tool call cards.
pub(crate) fn user_bubble(
    text: SharedString,
    id: String,
    md_style: &TextViewStyle,
    _window: &mut Window,
    _cx: &mut App,
) -> AnyElement {
    let (file_badges, body_text) = parse_local_file_links(text.as_ref());
    let mut inner = div()
        .max_w_full()
        .px_3()
        .py_2()
        .rounded(px(12.0))
        .bg(rgba((surface_active() << 8) | 0xE6))
        .border_1()
        .border_color(rgba((input_border_hover() << 8) | 0x55))
        .flex()
        .flex_col()
        .gap_1p5()
        .text_size(px(CONVERSATION_TEXT_SIZE));

    if !file_badges.is_empty() {
        inner = inner.child(render_file_badge_strip(&format!("{id}-file"), &file_badges));
    }
    if !body_text.trim().is_empty() {
        inner = inner.child(
            TextView::markdown(ElementId::Name(id.into()), SharedString::from(body_text))
                .selectable(true)
                .h_auto()
                .style(md_style.clone()),
        );
    }

    div()
        .w_full()
        .pl_8()
        .flex()
        .flex_row()
        .justify_end()
        .child(inner)
        .into_any_element()
}

/// Thinking body: the reasoning Markdown view indented behind a left
/// rail, rendered smaller/muted via ambient style inheritance.
pub(crate) fn thinking_body(
    text: SharedString,
    id: String,
    md_style: &TextViewStyle,
    _window: &mut Window,
    _cx: &mut App,
) -> AnyElement {
    div()
        .mt_1()
        .ml_1p5()
        .pl_3()
        .border_l_1()
        .border_color(rgb(border()))
        .text_xs()
        .text_color(rgb(text_muted()))
        .child(
            TextView::markdown(ElementId::Name(id.into()), text)
                .selectable(true)
                .h_auto()
                .style(md_style.clone()),
        )
        .into_any_element()
}

/// Icon + label shared by the committed disclosure header and the live
/// streaming header.
pub(crate) fn thinking_header_label() -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .child(
            svg()
                .path("icons/sparkles.svg")
                .size(px(12.0))
                .text_color(rgb(text_muted())),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(t!("ai_panel.thinking").to_string()),
        )
        .into_any_element()
}

/// Live streaming tail: selectable plain elements (instant per-token updates
/// without Markdown's 200ms debounce, while still allowing drag-select and
/// copy mid-stream). Carets mark the growing end while the stream is active.
pub(crate) fn streaming_block(
    id_prefix: impl Into<String>,
    reasoning: SharedString,
    content: SharedString,
    streaming: bool,
) -> AnyElement {
    let prefix = id_prefix.into();
    let mut col = div().flex().flex_col().gap_2().w_full();
    if reasoning.is_empty() && content.is_empty() {
        // Nothing streamed yet — show the contemplative 4-point sparkle
        // constellation alongside a shimmering "Thinking" sweep so the turn
        // feels visibly alive and distinct from active tool execution.
        return col
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .py_0p5()
                    .child(crate::components::progress::thinking_sparkle_loader(
                        ElementId::Name(format!("{prefix}-spinner").into()),
                        15.0,
                        input_border_focused(),
                    ))
                    .child(crate::components::progress::shimmer_text(
                        ElementId::Name(format!("{prefix}-thinking-shimmer").into()),
                        t!("ai_panel.thinking").to_string(),
                        px(12.5),
                        text_muted(),
                        text_primary(),
                    )),
            )
            .into_any_element();
    }
    if !reasoning.trim().is_empty() {
        let actively_thinking = streaming && content.trim().is_empty();
        let text = if actively_thinking {
            SharedString::from(format!("{reasoning}▍"))
        } else {
            reasoning
        };
        let header = if actively_thinking {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .child(crate::components::progress::thinking_sparkle_loader(
                    ElementId::Name(format!("{prefix}-reasoning-spinner").into()),
                    13.0,
                    input_border_focused(),
                ))
                .child(crate::components::progress::shimmer_text(
                    ElementId::Name(format!("{prefix}-reasoning-shimmer").into()),
                    t!("ai_panel.thinking").to_string(),
                    px(12.0),
                    text_muted(),
                    text_primary(),
                ))
                .into_any_element()
        } else {
            thinking_header_label()
        };
        col = col.child(
            div()
                .flex()
                .flex_col()
                .child(header)
                .child(
                    div()
                        .mt_1()
                        .ml_1p5()
                        .pl_3()
                        .border_l_1()
                        .border_color(rgb(border()))
                        .child(
                            SelectableText::new(
                                ElementId::Name(format!("{prefix}-reasoning").into()),
                                text,
                            )
                            .size(px(12.0))
                            .color(text_muted()),
                        ),
                ),
        );
    }
    if !content.trim().is_empty() {
        let text = if streaming {
            SharedString::from(format!("{content}▍"))
        } else {
            content
        };
        col = col.child(
            SelectableText::new(ElementId::Name(format!("{prefix}-content").into()), text)
                .size(px(CONVERSATION_TEXT_SIZE))
                .color(text_primary()),
        );
    }
    col.into_any_element()
}

// ---------------------------------------------------------------------------
// Local file attachment badges (`file://` / `local://` Markdown links)
// ---------------------------------------------------------------------------

/// Shared composer attachment state (used by both [`AiPanel`] and Blocks Mode's
/// inline `/agent` composer) with smooth `Presence` + inline `Reveal` animations.
#[derive(Default)]
pub(crate) struct AttachedFilesState {
    pub(crate) files: Vec<PathBuf>,
    snapshots: Vec<PathBuf>,
}

impl AttachedFilesState {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub(crate) fn add(&mut self, paths: Vec<PathBuf>) -> bool {
        let mut changed = false;
        for path in paths {
            if !self.files.iter().any(|p| p == &path) {
                self.files.push(path);
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn remove(&mut self, path: &Path) -> bool {
        let before = self.files.len();
        self.files.retain(|p| p != path);
        self.files.len() != before
    }

    pub(crate) fn take_all(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.files)
    }

    /// Take all attached files, serialize them as `[basename](file:///...)`
    /// Markdown links, and join with `draft`.
    pub(crate) fn take_as_markdown(&mut self, draft: &str) -> String {
        let trimmed = draft.trim();
        let attached = self.take_all();
        if attached.is_empty() {
            return trimmed.to_string();
        }
        let links: String = attached
            .iter()
            .map(|p| format_local_file_markdown_link(p))
            .collect::<Vec<_>>()
            .join(" ");
        if trimmed.is_empty() {
            links
        } else {
            format!("{links}\n\n{trimmed}")
        }
    }

    /// Render the smoothly animated wrapping strip of removable local file
    /// badges inside a composer box.
    pub(crate) fn render_row(
        &mut self,
        id_prefix: &str,
        visible: bool,
        px_pad: Pixels,
        on_remove: Rc<dyn Fn(PathBuf, &mut App)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let has_files = visible && !self.files.is_empty();
        let row_presence = Presence::new(
            ElementId::Name(format!("{id_prefix}-row-presence").into()),
            has_files,
            duration_moderate(),
            EASE_FLUID,
        )
        .sample(window, cx);
        if !row_presence.is_mounted() {
            self.snapshots.clear();
            return None;
        }
        if has_files {
            for p in &self.files {
                if !self.snapshots.iter().any(|s| s == p) {
                    self.snapshots.push(p.clone());
                }
            }
            let live_set: HashSet<&Path> = self.files.iter().map(PathBuf::as_path).collect();
            let mut keep = Vec::with_capacity(self.snapshots.len());
            for (ix, path) in self.snapshots.iter().enumerate() {
                let live = live_set.contains(path.as_path());
                let p = Presence::new(
                    ElementId::Name(
                        format!("{id_prefix}-p-{ix}-{}", path.to_string_lossy()).into(),
                    ),
                    live,
                    duration_fast(),
                    EASE_FLUID,
                )
                .sample(window, cx);
                if live || p.is_mounted() {
                    keep.push(path.clone());
                }
            }
            self.snapshots = keep;
        }
        if self.snapshots.is_empty() {
            return None;
        }

        let row_p = row_presence.progress.clamp(0.0, 1.0);
        let row_settled = has_files && row_p >= 0.999;
        let live_set: HashSet<&Path> = self.files.iter().map(PathBuf::as_path).collect();
        let mut badges = div()
            .w_full()
            .min_w_0()
            .px(px_pad)
            .pt_1()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_1();
        for (ix, path) in self.snapshots.iter().enumerate() {
            let live = live_set.contains(path.as_path());
            let label = file_badge_label(path);
            let rm_path = path.clone();
            let rm_cb = on_remove.clone();
            let badge = render_local_file_badge(
                format!("{id_prefix}-{ix}-{}", path.to_string_lossy()),
                &label,
                path,
                live.then(|| Rc::new(move |cx: &mut App| rm_cb(rm_path.clone(), cx)) as Rc<dyn Fn(&mut App)>),
            );
            badges = badges.child(
                Reveal::new(
                    ElementId::Name(
                        format!("{id_prefix}-rev-{ix}-{}", path.to_string_lossy()).into(),
                    ),
                    live || !has_files,
                )
                .collapse_inline()
                .slide_x(px(4.0))
                .enter(duration_fast(), EASE_FLUID)
                .exit(duration_fast(), EASE_STANDARD)
                .child(badge),
            );
        }
        if row_settled {
            Some(badges.into_any_element())
        } else {
            let est_rows = (self.snapshots.len().div_ceil(2)).clamp(1, 3) as f32;
            let max_h = est_rows * 26.0 + 8.0;
            Some(
                div()
                    .w_full()
                    .min_w_0()
                    .max_h(px(max_h * row_p))
                    .overflow_hidden()
                    .opacity(row_p)
                    .child(div().relative().top(px((1.0 - row_p) * 4.0)).child(badges))
                    .into_any_element(),
            )
        }
    }
}

/// Open the native OS file/directory picker and pass non-empty selections to `on_picked`.
pub(crate) fn pick_local_files(cx: &mut App, on_picked: impl FnOnce(Vec<PathBuf>, &mut App) + 'static) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: true,
        multiple: true,
        prompt: Some(t!("ai_panel.attach_file").to_string().into()),
    });
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = rx.await else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let _ = cx.update(|cx| on_picked(paths, cx));
    })
    .detach();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalFileBadge {
    pub(crate) label: String,
    pub(crate) path: PathBuf,
}

pub(crate) fn render_file_badge_strip(id_prefix: &str, badges: &[LocalFileBadge]) -> AnyElement {
    let mut row = div()
        .w_full()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1();
    for (bix, badge) in badges.iter().enumerate() {
        row = row.child(render_local_file_badge(
            format!("{id_prefix}-{bix}"),
            &badge.label,
            &badge.path,
            None,
        ));
    }
    row.into_any_element()
}

pub(crate) fn file_badge_label(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn percent_encode_path_for_uri(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn percent_decode_uri_path(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Serialize a local filesystem path as a standard `[basename](file:///...)`
/// Markdown link so both the AI model and CrabPort's badge parser can read it.
pub(crate) fn format_local_file_markdown_link(path: &Path) -> String {
    let label = file_badge_label(path)
        .replace('[', "(")
        .replace(']', ")");
    let raw = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_path_for_uri(&raw);
    if encoded.starts_with('/') {
        format!("[{label}](file://{encoded})")
    } else {
        format!("[{label}](file:///{encoded})")
    }
}

fn parse_local_file_uri(url: &str) -> Option<PathBuf> {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("file://").or_else(|| {
        trimmed
            .get(..7)
            .filter(|p| p.eq_ignore_ascii_case("file://"))
            .map(|_| &trimmed[7..])
    }) {
        r
    } else if let Some(r) = trimmed.strip_prefix("local://").or_else(|| {
        trimmed
            .get(..8)
            .filter(|p| p.eq_ignore_ascii_case("local://"))
            .map(|_| &trimmed[8..])
    }) {
        r
    } else {
        return None;
    };

    let without_host = rest
        .strip_prefix("localhost/")
        .map(|s| format!("/{s}"))
        .unwrap_or_else(|| rest.to_string());
    let decoded = percent_decode_uri_path(&without_host);
    if decoded.is_empty() {
        return None;
    }
    // Windows drive URI form `file:///C:/...` -> `C:/...`
    let b = decoded.as_bytes();
    let normalized = if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    Some(PathBuf::from(normalized))
}

/// Extract `[label](file://...)` and `[label](local://...)` Markdown hyperlinks
/// from `text`, returning the parsed badges and the remaining message text.
pub(crate) fn parse_local_file_links(text: &str) -> (Vec<LocalFileBadge>, String) {
    let mut badges: Vec<LocalFileBadge> = Vec::new();
    let mut remaining = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'[' {
            // Find matching `]` on the same line (skip nested `[` or newline).
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b']' && bytes[j] != b'\n' && bytes[j] != b'[' {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b']' && j + 1 < bytes.len() && bytes[j + 1] == b'(' {
                // Find matching `)` balancing simple parens inside path.
                let url_start = j + 2;
                let mut k = url_start;
                let mut depth = 0usize;
                while k < bytes.len() && bytes[k] != b'\n' {
                    if bytes[k] == b'(' {
                        depth += 1;
                    } else if bytes[k] == b')' {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                    }
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b')' {
                    let raw_label = &text[i + 1..j];
                    let raw_url = &text[url_start..k];
                    if let Some(path) = parse_local_file_uri(raw_url) {
                        let label = if raw_label.trim().is_empty() {
                            file_badge_label(&path)
                        } else {
                            raw_label.trim().to_string()
                        };
                        badges.push(LocalFileBadge { label, path });
                        i = k + 1;
                        // Eat a single separator space right after an inline badge.
                        if i < bytes.len() && bytes[i] == b' ' {
                            i += 1;
                        }
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        remaining.push(ch);
        i += ch.len_utf8();
    }

    let cleaned = remaining.trim().to_string();
    (badges, cleaned)
}

fn open_local_file_badge(path: &Path, cx: &mut App) {
    let target = crabport_blocks::OutputLinkTarget::LocalPath {
        path: path.to_path_buf(),
        is_dir: path.is_dir(),
    };
    crate::views::terminal::blocks::open_output_link(&target, cx);
}

pub(crate) fn render_local_file_badge(
    id: String,
    label: &str,
    path: &Path,
    on_remove: Option<Rc<dyn Fn(&mut App)>>,
) -> AnyElement {
    let is_dir = path.is_dir();
    let icon_path = crate::icons::file_type_icon(label, is_dir);
    let open_path = path.to_path_buf();
    let badge_id = ElementId::Name(id.clone().into());
    let rest_bg = rgba((command_bg() << 8) | 0xE6);
    let hover_bg = rgba((surface_hover() << 8) | 0xF0);

    div()
        .id(badge_id.clone())
        .h(px(22.0))
        .max_w(px(200.0))
        .px_1p5()
        .rounded(RADIUS_SM)
        .bg(rest_bg)
        .border_1()
        .border_color(rgba((border() << 8) | 0xB8))
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .cursor_pointer()
        .with_transition(badge_id)
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rest_bg)
            }
        })
        .on_click(move |_e, _w, cx| {
            cx.stop_propagation();
            open_local_file_badge(&open_path, cx);
        })
        .child(crate::icons::color_icon(icon_path, px(13.0)))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(TerminalView::mono_font_family())
                .text_size(px(11.0))
                .text_color(rgb(text_primary()))
                .child(label.to_string()),
        )
        .when_some(on_remove, |el, remove_cb| {
            el.child(
                div()
                    .id(ElementId::Name(format!("{id}-x").into()))
                    .size(px(14.0))
                    .rounded(px(3.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba((surface_active() << 8) | 0xCC)))
                    .on_click(move |_e, _w, cx| {
                        cx.stop_propagation();
                        remove_cb(cx);
                    })
                    .child(
                        svg()
                            .path("icons/x.svg")
                            .size(px(9.5))
                            .text_color(rgb(text_muted())),
                    ),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod file_badge_tests {
    use super::{PathBuf, format_local_file_markdown_link, parse_local_file_links};

    #[test]
    fn roundtrips_local_file_markdown_links_with_spaces_and_cjk() {
        let p = PathBuf::from("/Users/weed/Desktop/测试 目录/my app.rs");
        let md = format_local_file_markdown_link(&p);
        assert!(md.starts_with("[my app.rs](file:///"));
        let (badges, rest) = parse_local_file_links(&format!("{md}\n\n请检查这段代码"));
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].label, "my app.rs");
        assert_eq!(badges[0].path, p);
        assert_eq!(rest, "请检查这段代码");
    }

    #[test]
    fn parses_both_file_and_local_protocols_and_windows_drive_paths() {
        let text = "[nginx.conf](local:///etc/nginx/nginx.conf) [main.rs](file:///C:/dev/app/main.rs) inspect both";
        let (badges, rest) = parse_local_file_links(text);
        assert_eq!(badges.len(), 2);
        assert_eq!(badges[0].label, "nginx.conf");
        assert_eq!(badges[0].path, PathBuf::from("/etc/nginx/nginx.conf"));
        assert_eq!(badges[1].label, "main.rs");
        assert_eq!(badges[1].path, PathBuf::from("C:/dev/app/main.rs"));
        assert_eq!(rest, "inspect both");
    }
}
