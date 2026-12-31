//! Inline multi-turn `/agent` output block view for Blocks Mode.
//!
//! All user prompts (initial prompt and subsequent follow-ups), model
//! selection, and context-block selection happen in the shared bottom Blocks
//! composer (`input` area). This view renders the single Agent block's
//! multi-turn conversation thread and handles every tool authorization card
//! (Allow / Always Allow / Deny / Stop + live results) directly inside the
//! block.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabport_agent::{
    Agent, AgentSession, COMPACTED_HEADER, COMPACTION_PROMPT, CompactCall, CompactTurn, Executed,
    TerminalDescriptor, ToolKind, ToolOutcome, agent_tools, compaction_cut, compaction_transcript,
    system_prompt_with_terminals,
};
use crabport_ai::{
    AiError, ChatMessage, ChatRequest, ChatResponse, ChatStream, StreamEvent, ToolCall,
};
use crabport_blocks::BlockStatus;
use crabport_core::config::{self, ToolPermission};
use crabport_ssh::TunnelManager;
use crabport_terminal::terminal::ExecCancel;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::text::{TextView, TextViewStyle};
use crabport_core::t;

use crate::ai;
use crate::color::*;
use crate::components::button::Button;
use crate::motion::{RADIUS_MD, RADIUS_SM};
use crate::views::panel::ai::{
    AiSession, COMPACT_AT, COMPACT_KEEP, CONVERSATION_TEXT_SIZE, FALLBACK_CONTEXT_WINDOW,
    PaneSnapshot, SelectableText, ToolCallState, ToolCardCallbacks, ToolDecision, UiAgentSession,
    animated_disclosure, cached_model_catalog, conversation_md_style, new_session_id,
    render_shared_tool_card, snapshot_tab_terminals, streaming_block,
};
use crate::views::terminal::TerminalView;
use crate::views::terminal::blocks::{
    AGENT_PINK, BlockSearchHit, find_case_insensitive_ranges, is_scroll_handle_at_bottom,
};

/// Active per-block `Ctrl+F` search state synced from [`TerminalView`] into
/// a [`BlockAgentView`] when this Agent block is the search target.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentSearchState {
    /// True while the floating `Ctrl+F` search bar is open on this block.
    pub bar_open: bool,
    /// Active case-insensitive query string (empty when idle).
    pub query: String,
    /// When `true`, hide turns that do not match `query`.
    pub filter_only: bool,
    /// 0-based occurrence index currently focused by `Enter` / `Shift+Enter`.
    pub active_occ: Option<usize>,
}

/// Compact metadata for one terminal block explicitly attached as context to a
/// user turn inside a [`BlockAgentView`] (preserves block type so native
/// shell blocks and Agent blocks render with distinct icons & accent colors).
#[derive(Clone, Debug)]
pub struct AttachedContextChip {
    pub is_agent: bool,
    pub label: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnRole {
    User,
    Assistant,
    Summary,
}

struct AgentTurn {
    role: TurnRole,
    /// Human-readable content shown inside the block bubble.
    content: SharedString,
    /// Full wire payload sent to the model (may include attached block context
    /// on user turns while `content` stays concise for display).
    wire_content: SharedString,
    /// Terminal blocks explicitly attached to this user turn (rendered as
    /// color-coded chips above the prompt bubble).
    context_chips: Vec<AttachedContextChip>,
    reasoning: SharedString,
    reasoning_expanded: bool,
    tool_calls: Vec<Rc<ToolCallState>>,
}

struct QueuedTurn {
    display_text: String,
    wire_text: String,
    context_chips: Vec<AttachedContextChip>,
}

struct CompactionPlan {
    cut: usize,
    stream: ChatStream,
}

/// Output-only multi-turn AI agent view rendered inside a single Blocks
/// command block, with all tool authorizations rendered and operated inline.
pub struct BlockAgentView {
    pane_id: u64,
    block_id: u64,
    session_id: String,
    session: AiSession,
    focus_handle: FocusHandle,
    outer_scroll: ScrollHandle,
    pending_scroll_bottom: bool,
    agent: Agent,
    tunnel_managers: HashMap<u64, Arc<TunnelManager>>,
    cached_terminals: Vec<TerminalDescriptor>,
    messages: Vec<AgentTurn>,
    stream_buf: String,
    stream_reasoning: String,
    stream_pending: String,
    stream_pending_reasoning: String,
    stream_pending_chars: usize,
    stream_pending_reasoning_chars: usize,
    finish_pending: Option<(u64, Result<ChatResponse, AiError>)>,
    reveal_ticking: bool,
    stream: Option<ChatStream>,
    generation: u64,
    compaction: Option<CompactionPlan>,
    context_used: usize,
    status_note: Option<String>,
    error: Option<String>,
    queue: Vec<QueuedTurn>,
    search: AgentSearchState,
    on_status_changed: Option<Rc<dyn Fn(BlockStatus, &mut App)>>,
    on_focused: Option<Rc<dyn Fn(&mut App)>>,
}

impl BlockAgentView {
    pub fn new(
        pane_id: u64,
        block_id: u64,
        session: AiSession,
        outer_scroll: ScrollHandle,
        on_status_changed: Option<Rc<dyn Fn(BlockStatus, &mut App)>>,
        on_focused: Option<Rc<dyn Fn(&mut App)>>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            pane_id,
            block_id,
            session_id: new_session_id(),
            session,
            focus_handle: cx.focus_handle(),
            outer_scroll,
            pending_scroll_bottom: true,
            agent: Agent::new(),
            tunnel_managers: HashMap::new(),
            cached_terminals: Vec::new(),
            messages: Vec::new(),
            stream_buf: String::new(),
            stream_reasoning: String::new(),
            stream_pending: String::new(),
            stream_pending_reasoning: String::new(),
            stream_pending_chars: 0,
            stream_pending_reasoning_chars: 0,
            finish_pending: None,
            reveal_ticking: false,
            stream: None,
            generation: 0,
            compaction: None,
            context_used: 0,
            status_note: None,
            error: None,
            queue: Vec::new(),
            search: AgentSearchState::default(),
            on_status_changed,
            on_focused,
        }
    }

    /// Sync the per-block `Ctrl+F` search state from `TerminalView`.
    /// No-ops when unchanged so idle renders never trigger redundant repaints.
    pub fn set_search_state(&mut self, next: AgentSearchState, cx: &mut Context<Self>) {
        if self.search != next {
            self.search = next;
            cx.notify();
        }
    }

    /// Lightweight content revision hash so `TerminalView` automatically
    /// refreshes `Ctrl+F` search hits as Agent replies or tool outputs stream in.
    pub fn search_content_rev(&self) -> u64 {
        let mut h: u64 = (self.messages.len() as u64).wrapping_mul(31);
        for m in &self.messages {
            h = h.wrapping_mul(31).wrapping_add(m.content.len() as u64);
            h = h.wrapping_mul(31).wrapping_add(m.reasoning.len() as u64);
            for c in &m.tool_calls {
                h = h
                    .wrapping_mul(31)
                    .wrapping_add(c.call.arguments.len() as u64)
                    .wrapping_add(c.result.as_ref().map_or(0, |r| r.len() as u64));
            }
        }
        h = h
            .wrapping_mul(31)
            .wrapping_add(self.stream_buf.len() as u64)
            .wrapping_add(self.stream_reasoning.len() as u64);
        h
    }

    /// Scan all turns, tool calls, and live stream buffers inside this Agent
    /// block for case-insensitive matches of `query`.
    pub fn search_match_hits(&self, query: &str, filter_only: bool) -> Vec<BlockSearchHit> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        let mut occ_in_block = 0usize;
        let mut display_turn_idx = 0usize;

        for (turn_ix, msg) in self.messages.iter().enumerate() {
            let mut turn_matches = 0usize;
            match msg.role {
                TurnRole::User | TurnRole::Summary => {
                    turn_matches += find_case_insensitive_ranges(msg.content.as_ref(), query).len();
                }
                TurnRole::Assistant => {
                    if !msg.reasoning.trim().is_empty() {
                        turn_matches +=
                            find_case_insensitive_ranges(msg.reasoning.as_ref(), query).len();
                    }
                    if !msg.content.trim().is_empty() {
                        turn_matches +=
                            find_case_insensitive_ranges(msg.content.as_ref(), query).len();
                    }
                    for call in &msg.tool_calls {
                        turn_matches += Self::count_tool_call_matches(call, query);
                    }
                }
            }
            if turn_matches > 0 {
                let d_idx = if filter_only {
                    let i = display_turn_idx;
                    display_turn_idx += 1;
                    i
                } else {
                    turn_ix
                };
                for _ in 0..turn_matches {
                    hits.push(BlockSearchHit {
                        block_id: self.block_id,
                        line_idx: turn_ix,
                        display_line_idx: d_idx,
                        occ_in_block,
                    });
                    occ_in_block += 1;
                }
            }
        }

        let stream_matches = find_case_insensitive_ranges(&self.stream_reasoning, query).len()
            + find_case_insensitive_ranges(&self.stream_buf, query).len();
        if stream_matches > 0 {
            let turn_ix = self.messages.len();
            let d_idx = if filter_only {
                display_turn_idx
            } else {
                turn_ix
            };
            for _ in 0..stream_matches {
                hits.push(BlockSearchHit {
                    block_id: self.block_id,
                    line_idx: turn_ix,
                    display_line_idx: d_idx,
                    occ_in_block,
                });
                occ_in_block += 1;
            }
        }

        hits
    }

    fn count_tool_call_matches(call: &ToolCallState, query: &str) -> usize {
        let mut count =
            find_case_insensitive_ranges(&crate::views::panel::ai::tool_title(&call.call.name), query)
                .len();
        count += find_case_insensitive_ranges(&call.call.arguments, query).len();
        if let Some(res) = &call.result {
            count += find_case_insensitive_ranges(res, query).len();
        }
        count
    }

    /// Submit a prompt (initial or follow-up) from the shared bottom Blocks
    /// input composer into this single Agent block. If the block is currently
    /// busy streaming or awaiting tool approvals, the prompt is queued cleanly.
    pub fn send_user_message(
        &mut self,
        display_text: String,
        wire_text: String,
        context_chips: Vec<AttachedContextChip>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = display_text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if self.is_busy() {
            self.queue.push(QueuedTurn {
                display_text: trimmed,
                wire_text,
                context_chips,
            });
            cx.notify();
            return;
        }
        if ai::resolve_provider_session(cx, &self.session_id).is_none() {
            self.messages.push(AgentTurn {
                role: TurnRole::User,
                content: trimmed.clone().into(),
                wire_content: wire_text.into(),
                context_chips,
                reasoning: SharedString::default(),
                reasoning_expanded: false,
                tool_calls: Vec::new(),
            });
            self.error = Some(t!("ai_panel.not_configured").to_string());
            self.emit_status(cx);
            cx.notify();
            return;
        }
        self.commit_and_send(trimmed, wire_text, context_chips, cx);
    }

    /// Cancel an active stream or compaction (called from the bottom input's
    /// Stop button).
    pub fn cancel_active_stream(&mut self, cx: &mut Context<Self>) {
        self.stop_streams();
        cx.notify();
    }

    /// True while a model reply stream or context compaction is actively running.
    pub fn is_streaming_or_compacting(&self) -> bool {
        self.stream.is_some() || self.compaction.is_some()
    }

    /// True when one or more follow-up inputs are queued behind the active turn.
    pub fn has_queued(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Cancel the in-flight turn / pending tool calls and immediately send the
    /// next queued follow-up (mirrors `AiPanel`'s bare-Enter advance rule).
    pub fn send_queued_cancel_run(&mut self, cx: &mut Context<Self>) {
        if self.queue.is_empty() {
            return;
        }
        self.stop_streams();
        self.stream = None;
        self.compaction = None;
        self.status_note = None;
        self.stream_pending.clear();
        self.stream_pending_reasoning.clear();
        self.stream_pending_chars = 0;
        self.stream_pending_reasoning_chars = 0;
        self.finish_pending = None;
        self.generation += 1;

        for msg_ix in 0..self.messages.len() {
            for call_ix in 0..self.messages[msg_ix].tool_calls.len() {
                let Some(state) = self.tool_state_mut(msg_ix, call_ix) else {
                    continue;
                };
                if state.running {
                    state.cancel.cancel();
                    state.cancelled = true;
                    state.table = None;
                    state.result = Some(t!("ai_panel.tool_wait_stopped").to_string());
                    state.running = false;
                    state.ran_for = state.started_at.map(|s| s.elapsed());
                } else if state.decision == ToolDecision::Pending && state.result.is_none() {
                    state.decision = ToolDecision::Denied;
                    state.result = Some(t!("ai_panel.tool_cancelled_by_run").to_string());
                }
            }
        }
        self.refresh_context_used();
        let next = self.queue.remove(0);
        self.commit_and_send(next.display_text, next.wire_text, next.context_chips, cx);
        cx.notify();
    }

    /// Release any window-bound state before macOS background parking while
    /// preserving full conversation history and live streams.
    pub fn prepare_for_background(&mut self) {}

    /// Rebind this inline Agent block to a freshly created `CrabportApp`
    /// instance after reopening from macOS background.
    pub fn rebind_session(&mut self, session: AiSession) {
        self.session = session;
    }

    /// Number of user turns inside this Agent block (initial + follow-ups).
    pub fn user_turn_count(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.role == TurnRole::User)
            .count()
    }

    /// Number of tool calls currently awaiting user approval inside this block.
    pub fn awaiting_approval_count(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .filter(|c| c.decision == ToolDecision::Pending)
            .count()
    }

    /// True while streaming, compacting, running a tool, or waiting for tool
    /// approval.
    pub fn is_busy(&self) -> bool {
        self.stream.is_some()
            || self.finish_pending.is_some()
            || self.compaction.is_some()
            || self.pending_tool_calls() > 0
    }

    /// Stop any active stream, compaction, or running tool call inside this
    /// Agent block without triggering a follow-up turn (safe to call while
    /// clearing or evicting blocks from `TerminalView`).
    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.stop_streams();
        self.stream = None;
        self.compaction = None;
        self.finish_pending = None;
        self.stream_pending.clear();
        self.stream_pending_reasoning.clear();
        self.stream_pending_chars = 0;
        self.stream_pending_reasoning_chars = 0;
        self.status_note = None;
        self.queue.clear();
        for msg_ix in 0..self.messages.len() {
            for call_ix in 0..self.messages[msg_ix].tool_calls.len() {
                if let Some(state) = self.tool_state_mut(msg_ix, call_ix)
                    && state.running
                {
                    state.cancel.cancel();
                    state.cancelled = true;
                    state.running = false;
                    state.table = None;
                    state.result = Some(t!("ai_panel.tool_wait_stopped").to_string());
                    state.ran_for = state.started_at.map(|s| s.elapsed());
                }
            }
        }
        cx.notify();
    }

    /// Plain-text transcript of this multi-turn Agent block (used by the block
    /// header's Copy Output button).
    pub fn plain_transcript(&self) -> String {
        let mut out = String::new();
        for msg in &self.messages {
            match msg.role {
                TurnRole::User => {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str("User:\n");
                    out.push_str(msg.content.as_ref());
                }
                TurnRole::Summary => {
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str("[Compacted context]\n");
                    out.push_str(msg.content.as_ref());
                }
                TurnRole::Assistant => {
                    if !msg.content.trim().is_empty() {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str("Assistant:\n");
                        out.push_str(msg.content.as_ref());
                    }
                    for call in &msg.tool_calls {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str(&format!("[Tool: {}]", call.call.name));
                        if let Some(cmd) = call.arg_str("command") {
                            out.push_str(&format!(" `{cmd}`"));
                        }
                        if let Some(res) = &call.result
                            && !res.trim().is_empty()
                        {
                            out.push('\n');
                            out.push_str(res.trim());
                        }
                    }
                }
            }
        }
        if !self.stream_buf.trim().is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str("Assistant:\n");
            out.push_str(&self.stream_buf);
        }
        out
    }

    fn current_block_status(&self) -> BlockStatus {
        if self.is_busy() {
            BlockStatus::Running
        } else if self.error.is_some() {
            BlockStatus::Failed(1)
        } else if self.messages.iter().any(|m| m.role == TurnRole::Assistant) {
            BlockStatus::Success
        } else {
            BlockStatus::Done
        }
    }

    fn emit_status(&self, cx: &mut Context<Self>) {
        if let Some(cb) = self.on_status_changed.clone() {
            let status = self.current_block_status();
            cx.defer(move |cx| cb(status, cx));
        }
    }

    fn context_window(&self) -> usize {
        let ai = config::snapshot().ai;
        let (_, windows) = cached_model_catalog();
        ai.active_provider()
            .and_then(|entry| windows.get(&format!("{}|{}", entry.id, ai.model)).copied())
            .unwrap_or(FALLBACK_CONTEXT_WINDOW)
    }

    fn stick_to_bottom_if_at_end(&mut self) {
        if is_scroll_handle_at_bottom(&self.outer_scroll) {
            self.pending_scroll_bottom = true;
        }
    }

    fn commit_and_send(
        &mut self,
        display_text: String,
        wire_text: String,
        context_chips: Vec<AttachedContextChip>,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.messages.push(AgentTurn {
            role: TurnRole::User,
            content: display_text.into(),
            wire_content: wire_text.into(),
            context_chips,
            reasoning: SharedString::default(),
            reasoning_expanded: false,
            tool_calls: Vec::new(),
        });
        // Sending a fresh prompt always pins to the newest content.
        self.pending_scroll_bottom = true;
        self.continue_after_tools(cx);
    }

    fn send_queued(&mut self, cx: &mut Context<Self>) {
        if self.queue.is_empty() || self.is_busy() {
            return;
        }
        let next = self.queue.remove(0);
        self.commit_and_send(next.display_text, next.wire_text, next.context_chips, cx);
        cx.notify();
    }

    fn stop_streams(&mut self) {
        if let Some(stream) = &self.stream {
            stream.cancel();
        }
        if let Some(plan) = &self.compaction {
            plan.stream.cancel();
        }
    }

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
        self.emit_status(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            while let Some(event) = stream.next_event().await {
                let _ = this.update(cx, |view, cx| {
                    if view.generation != generation {
                        return;
                    }
                    match event {
                        StreamEvent::Content(chunk) => {
                            view.stream_pending_chars += chunk.chars().count();
                            view.stream_pending.push_str(&chunk);
                        }
                        StreamEvent::Reasoning(chunk) => {
                            view.stream_pending_reasoning_chars += chunk.chars().count();
                            view.stream_pending_reasoning.push_str(&chunk);
                        }
                        _ => return,
                    }
                    view.ensure_reveal_ticker(cx);
                });
            }
            let outcome = stream.result().await;
            let _ = this.update(cx, |view, cx| {
                if view.generation == generation {
                    view.finish_turn(outcome, cx);
                }
            });
        })
        .detach();
    }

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

    fn reveal_step(&mut self, cx: &mut Context<Self>) -> bool {
        fn reveal_into(
            pending: &mut String,
            pending_chars: &mut usize,
            shown: &mut String,
        ) -> bool {
            if pending.is_empty() {
                return false;
            }
            let steps = (*pending_chars / 6).clamp(3, 240);
            let split = pending
                .char_indices()
                .nth(steps)
                .map(|(i, _)| i)
                .unwrap_or(pending.len());
            let head: String = pending.drain(..split).collect();
            *pending_chars = pending_chars.saturating_sub(head.chars().count());
            shown.push_str(&head);
            true
        }

        let stick = is_scroll_handle_at_bottom(&self.outer_scroll);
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
                self.pending_scroll_bottom = true;
            }
            cx.notify();
        }
        if !self.stream_pending.is_empty() || !self.stream_pending_reasoning.is_empty() {
            return true;
        }
        if let Some((generation, outcome)) = self.finish_pending.take()
            && self.generation == generation
        {
            self.finalize_turn(outcome, cx);
        }
        false
    }

    fn ensure_reveal_ticker(&mut self, cx: &mut Context<Self>) {
        if self.reveal_ticking {
            return;
        }
        self.reveal_ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                smol::Timer::after(Duration::from_millis(16)).await;
                let keep = this
                    .update(cx, |view, cx| view.reveal_step(cx))
                    .unwrap_or(false);
                if !keep {
                    let _ = this.update(cx, |view, _| view.reveal_ticking = false);
                    return;
                }
            }
        })
        .detach();
    }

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
                if !calls.is_empty() {
                    self.push_tool_calls(calls, cx);
                }
            }
            Err(AiError::Cancelled) => {
                self.push_partial(partial, partial_reasoning, Vec::new());
            }
            Err(err) => {
                self.push_partial(partial, partial_reasoning, Vec::new());
                self.error = Some(err.to_string());
            }
        }
        self.stick_to_bottom_if_at_end();
        self.refresh_context_used();
        self.emit_status(cx);
        cx.notify();
        self.send_queued(cx);
    }

    fn push_partial(
        &mut self,
        content: String,
        reasoning: String,
        tool_calls: Vec<Rc<ToolCallState>>,
    ) {
        if content.trim().is_empty() && reasoning.trim().is_empty() && tool_calls.is_empty() {
            return;
        }
        let shared: SharedString = content.into();
        self.messages.push(AgentTurn {
            role: TurnRole::Assistant,
            content: shared.clone(),
            wire_content: shared,
            context_chips: Vec::new(),
            reasoning: reasoning.into(),
            reasoning_expanded: false,
            tool_calls,
        });
    }

    fn push_tool_calls(&mut self, calls: Vec<ToolCall>, cx: &mut Context<Self>) {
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
            .is_some_and(|m| m.role == TurnRole::Assistant && m.tool_calls.is_empty());
        if attach_to_last {
            self.messages.last_mut().unwrap().tool_calls = states;
        } else {
            self.messages.push(AgentTurn {
                role: TurnRole::Assistant,
                content: SharedString::default(),
                wire_content: SharedString::default(),
                context_chips: Vec::new(),
                reasoning: SharedString::default(),
                reasoning_expanded: false,
                tool_calls: states,
            });
        }

        let msg_ix = self.messages.len() - 1;
        let agent_cfg = config::snapshot().ai.agent;
        let preset: Vec<(usize, ToolPermission)> = self.messages[msg_ix]
            .tool_calls
            .iter()
            .enumerate()
            .filter(|(_, s)| s.decision == ToolDecision::Pending)
            .map(|(call_ix, s)| (call_ix, agent_cfg.permission(&s.call.name)))
            .filter(|(_, p)| *p != ToolPermission::Confirm)
            .collect();

        for (call_ix, permission) in preset {
            auto_resolved = true;
            match permission {
                ToolPermission::Allow => self.run_tool(msg_ix, call_ix, cx),
                _ => self.settle_tool_result(
                    msg_ix,
                    call_ix,
                    t!("ai_panel.tool_denied_policy").to_string(),
                    ToolDecision::Denied,
                    cx,
                ),
            }
        }

        self.stick_to_bottom_if_at_end();
        self.emit_status(cx);
        cx.notify();
        if auto_resolved {
            self.maybe_continue_after_tools(cx);
        }
    }

    fn pending_tool_calls(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .filter(|c| c.decision == ToolDecision::Pending || c.running)
            .count()
    }

    fn running_tool_count(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .filter(|c| c.running)
            .count()
    }

    fn tool_state_mut(&mut self, msg_ix: usize, call_ix: usize) -> Option<&mut ToolCallState> {
        self.messages
            .get_mut(msg_ix)?
            .tool_calls
            .get_mut(call_ix)
            .map(Rc::make_mut)
    }

    fn resolve_tool(
        &mut self,
        msg_ix: usize,
        call_ix: usize,
        allow: bool,
        always_allow: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.tool_state_mut(msg_ix, call_ix) else {
            return;
        };
        if state.decision != ToolDecision::Pending {
            return;
        }
        let tool_name = state.call.name.clone();
        if state.args.is_none() {
            self.settle_tool_result(
                msg_ix,
                call_ix,
                t!("ai_panel.tool_bad_args").to_string(),
                ToolDecision::Denied,
                cx,
            );
            return;
        }
        if !allow {
            self.settle_tool_result(
                msg_ix,
                call_ix,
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
            let sibling_indices: Vec<usize> = self.messages[msg_ix]
                .tool_calls
                .iter()
                .enumerate()
                .filter(|(ix, c)| {
                    *ix != call_ix
                        && c.decision == ToolDecision::Pending
                        && c.call.name == tool_name
                })
                .map(|(ix, _)| ix)
                .collect();
            self.run_tool(msg_ix, call_ix, cx);
            for sib in sibling_indices {
                self.run_tool(msg_ix, sib, cx);
            }
            return;
        }
        self.run_tool(msg_ix, call_ix, cx);
    }

    fn run_tool(&mut self, msg_ix: usize, call_ix: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_ix, call_ix) else {
            return;
        };
        let name = state.call.name.clone();
        let Some(args) = state.args.clone() else {
            self.settle_tool_result(
                msg_ix,
                call_ix,
                t!("ai_panel.tool_bad_args").to_string(),
                ToolDecision::Denied,
                cx,
            );
            return;
        };
        let Some(session) = self.agent_session(cx) else {
            self.settle_tool_result(
                msg_ix,
                call_ix,
                t!("ai_panel.tool_terminal_closed").to_string(),
                ToolDecision::Allowed,
                cx,
            );
            return;
        };
        if let Some(state) = self.tool_state_mut(msg_ix, call_ix) {
            state.started_at = Some(Instant::now());
        }
        match self.agent.run(&session, &name, &args) {
            Executed::Done(outcome) => self.finish_tool(msg_ix, call_ix, outcome, cx),
            Executed::Refused(reason) => {
                self.settle_tool_result(msg_ix, call_ix, reason, ToolDecision::Denied, cx)
            }
            Executed::Pending { outcome, cancel } => {
                if let Some(state) = self.tool_state_mut(msg_ix, call_ix) {
                    state.decision = ToolDecision::Allowed;
                    state.running = true;
                    state.cancel = cancel;
                }
                self.emit_status(cx);
                cx.notify();
                self.spawn_elapsed_ticker(cx);
                let entity = cx.entity().downgrade();
                cx.spawn(async move |_this, cx| {
                    let outcome = outcome.recv().await.unwrap_or_else(|_| {
                        ToolOutcome::text(t!("ai_panel.tool_exec_capture_failed").to_string())
                    });
                    let _ = entity.update(cx, |view, cx| {
                        view.finish_tool(msg_ix, call_ix, outcome, cx);
                    });
                })
                .detach();
            }
        }
    }

    fn finish_tool(
        &mut self,
        msg_ix: usize,
        call_ix: usize,
        outcome: ToolOutcome,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.tool_state_mut(msg_ix, call_ix) {
            if state.cancelled {
                return;
            }
            state.result = Some(outcome.text);
            state.table = outcome.table;
            state.exit_code = outcome.exit_code;
            state.timed_out = outcome.timed_out;
            state.cancelled = outcome.cancelled;
            state.running = false;
            state.ran_for = state.started_at.map(|s| s.elapsed());
            if state.decision == ToolDecision::Pending {
                state.decision = ToolDecision::Allowed;
            }
        }
        self.settle_tool(msg_ix, call_ix, cx);
    }

    fn settle_tool_result(
        &mut self,
        msg_ix: usize,
        call_ix: usize,
        result: String,
        decision: ToolDecision,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.tool_state_mut(msg_ix, call_ix) {
            state.decision = decision;
            state.result = Some(result);
            state.running = false;
        }
        self.settle_tool(msg_ix, call_ix, cx);
    }

    fn settle_tool(&mut self, msg_ix: usize, call_ix: usize, cx: &mut Context<Self>) {
        if let Some(state) = self.tool_state_mut(msg_ix, call_ix) {
            state.expanded = false;
        }
        self.stick_to_bottom_if_at_end();
        self.refresh_context_used();
        self.emit_status(cx);
        self.maybe_continue_after_tools(cx);
        cx.notify();
    }

    fn stop_tool_call(&mut self, msg_ix: usize, call_ix: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_ix, call_ix) else {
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
            cx.notify();
            return;
        }
        state.cancelled = true;
        state.table = None;
        state.result = Some(t!("ai_panel.tool_wait_stopped").to_string());
        state.running = false;
        state.ran_for = state.started_at.map(|s| s.elapsed());
        self.settle_tool(msg_ix, call_ix, cx);
    }

    fn toggle_tool_card(&mut self, msg_ix: usize, call_ix: usize, cx: &mut Context<Self>) {
        let Some(state) = self.tool_state_mut(msg_ix, call_ix) else {
            return;
        };
        if state.running || state.decision == ToolDecision::Pending {
            return;
        }
        state.expanded = !state.expanded;
        cx.notify();
    }

    fn toggle_thinking(&mut self, msg_ix: usize, cx: &mut Context<Self>) {
        if let Some(msg) = self.messages.get_mut(msg_ix) {
            msg.reasoning_expanded = !msg.reasoning_expanded;
            cx.notify();
        }
    }

    fn spawn_elapsed_ticker(&self, cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                smol::Timer::after(Duration::from_millis(500)).await;
                let alive = this
                    .update(cx, |view, cx| {
                        if view.running_tool_count() == 0 {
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

    fn agent_session(&mut self, cx: &mut Context<Self>) -> Option<Arc<dyn AgentSession>> {
        let snapped = snapshot_tab_terminals(&self.session, cx);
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
        Some(Arc::new(UiAgentSession::new_inline(
            self.session.tab_id,
            active,
            peers,
            self.session.tunnels.clone(),
            self.session.registry_commands.clone(),
        )))
    }

    fn wire_history(&self) -> Vec<ChatMessage> {
        let mut wire = Vec::with_capacity(self.messages.len() + 1);
        wire.push(ChatMessage::system(system_prompt_with_terminals(
            &self.cached_terminals,
        )));
        for msg in &self.messages {
            match msg.role {
                TurnRole::User => wire.push(ChatMessage::user(msg.wire_content.to_string())),
                TurnRole::Summary => wire.push(ChatMessage::user(format!(
                    "{COMPACTED_HEADER}{}",
                    msg.content
                ))),
                TurnRole::Assistant => {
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

    fn maybe_continue_after_tools(&mut self, cx: &mut Context<Self>) {
        if self
            .messages
            .iter()
            .flat_map(|m| m.tool_calls.iter())
            .any(|c| c.result.is_none())
        {
            return;
        }
        self.continue_after_tools(cx);
    }

    fn continue_after_tools(&mut self, cx: &mut Context<Self>) {
        if self.stream.is_some() || self.compaction.is_some() {
            return;
        }
        self.refresh_context_used();
        if self.needs_compaction() && self.start_compaction(cx) {
            return;
        }
        self.start_turn(cx);
    }

    fn start_turn(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = ai::resolve_provider_session(cx, &self.session_id) else {
            self.error = Some(t!("ai_panel.not_configured").to_string());
            self.emit_status(cx);
            cx.notify();
            return;
        };
        self.cached_terminals = snapshot_tab_terminals(&self.session, cx)
            .into_iter()
            .map(|(_, d, _)| d)
            .collect();
        let model = config::snapshot().ai.model;
        let request = ChatRequest::new(model)
            .with_messages(self.wire_history())
            .with_tools(agent_tools());
        self.start_stream(provider, request, cx);
    }

    fn refresh_context_used(&mut self) {
        let model = config::snapshot().ai.model;
        let request = ChatRequest::new(model)
            .with_messages(self.wire_history())
            .with_tools(agent_tools());
        self.context_used = request.estimated_tokens();
    }

    fn needs_compaction(&self) -> bool {
        self.context_used as f32 >= self.context_window() as f32 * COMPACT_AT
    }

    fn compact_turns(&self, count: usize) -> Vec<CompactTurn<'_>> {
        self.messages[..count]
            .iter()
            .map(|msg| CompactTurn {
                role: match msg.role {
                    TurnRole::User => crabport_agent::TurnRole::User,
                    TurnRole::Assistant => crabport_agent::TurnRole::Assistant,
                    TurnRole::Summary => crabport_agent::TurnRole::Summary,
                },
                content: &msg.wire_content,
                tool_calls: msg
                    .tool_calls
                    .iter()
                    .map(|c| CompactCall {
                        name: &c.call.name,
                        arguments: &c.call.arguments,
                        result: c.result.as_deref(),
                    })
                    .collect(),
            })
            .collect()
    }

    fn start_compaction(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(provider) = ai::resolve_provider_session(cx, &self.session_id) else {
            return false;
        };
        let keep = (self.context_window() as f32 * COMPACT_KEEP) as usize;
        let cut = compaction_cut(&self.compact_turns(self.messages.len()), keep);
        if cut == 0 {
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
        self.status_note = Some(t!("ai_panel.compacting").to_string());
        self.emit_status(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            while stream.next_event().await.is_some() {}
            let outcome = stream.result().await;
            let _ = this.update(cx, |view, cx| {
                if view.generation == generation {
                    view.finish_compaction(outcome, cx);
                }
            });
        })
        .detach();
        true
    }

    fn finish_compaction(
        &mut self,
        outcome: Result<ChatResponse, AiError>,
        cx: &mut Context<Self>,
    ) {
        let Some(plan) = self.compaction.take() else {
            return;
        };
        self.status_note = None;
        match outcome {
            Ok(response) => {
                let summary = response.message.content.trim().to_string();
                if summary.is_empty() {
                    self.error = Some(t!("ai_panel.compact_failed").to_string());
                } else {
                    let shared: SharedString = summary.into();
                    self.messages.drain(..plan.cut);
                    self.messages.insert(
                        0,
                        AgentTurn {
                            role: TurnRole::Summary,
                            content: shared.clone(),
                            wire_content: shared,
                            context_chips: Vec::new(),
                            reasoning: SharedString::default(),
                            reasoning_expanded: false,
                            tool_calls: Vec::new(),
                        },
                    );
                    self.refresh_context_used();
                }
            }
            Err(AiError::Cancelled) => {
                self.emit_status(cx);
                cx.notify();
                return;
            }
            Err(err) => {
                self.error = Some(format!("{}: {err}", t!("ai_panel.compact_failed")));
            }
        }
        self.start_turn(cx);
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn render_tool_card(
        &self,
        msg_ix: usize,
        call_ix: usize,
        state: Rc<ToolCallState>,
        terminals: &[TerminalDescriptor],
        md_style: &TextViewStyle,
        entity: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let pane_id = self.pane_id;
        let block_id = self.block_id;
        let name = state.call.name.clone();
        let kind = ToolKind::of(&name);

        let multi_pane = terminals.len() > 1;
        let active_term = terminals
            .iter()
            .find(|t| t.is_active)
            .or_else(|| terminals.first());
        let is_terminal_scoped = name != "terminal_list"
            && matches!(
                kind,
                ToolKind::TerminalRead
                    | ToolKind::ExecCapture
                    | ToolKind::Run
                    | ToolKind::Tunnel
                    | ToolKind::Sftp
            );
        let explicit_target = state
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
            })
            .or(active_term);
        let target_terminal: Option<String> =
            if is_terminal_scoped && (multi_pane || explicit_target.is_some()) {
                match (explicit_target, matched_term) {
                    (_, Some(desc)) => Some(format!("#{} · {}", desc.id, desc.label)),
                    (Some(raw), None) => Some(raw.to_string()),
                    (None, None) => None,
                }
            } else {
                None
            };
        let cwd = matched_term.and_then(|d| d.cwd.as_deref());
        let target_pane_id = matched_term.and_then(|d| d.id.parse::<u64>().ok());
        let tunnel = if kind == ToolKind::Tunnel {
            let mgr = target_pane_id
                .and_then(|pid| self.tunnel_managers.get(&pid))
                .or_else(|| self.tunnel_managers.values().next());
            state.arg_str("tunnel_id").map(|token| {
                self.agent
                    .describe_tunnel_token(mgr, token)
                    .unwrap_or_else(|| {
                        token
                            .strip_prefix('t')
                            .and_then(|num| num.parse::<i64>().ok())
                            .and_then(|config_id| {
                                self.session
                                    .tunnels
                                    .list()
                                    .into_iter()
                                    .find(|v| v.id == config_id)
                            })
                            .map(|v| format!("{} {} ({})", token, v.name, v.kind.as_str()))
                            .unwrap_or_else(|| token.to_string())
                    })
            })
        } else {
            None
        };

        let id_prefix = format!("blk-agent-{pane_id}-{block_id}-tool-{msg_ix}-{call_ix}");
        let e_toggle = entity.clone();
        let e_allow = entity.clone();
        let e_always = entity.clone();
        let e_deny = entity.clone();
        let e_stop = entity.clone();

        render_shared_tool_card(
            id_prefix,
            state,
            cwd,
            target_terminal.as_deref(),
            tunnel.as_deref(),
            md_style,
            ToolCardCallbacks {
                on_toggle: Rc::new(move |cx| {
                    let _ = e_toggle.update(cx, |v, cx| v.toggle_tool_card(msg_ix, call_ix, cx));
                }),
                on_allow: Rc::new(move |cx| {
                    let _ = e_allow.update(cx, |v, cx| {
                        v.resolve_tool(msg_ix, call_ix, true, false, cx)
                    });
                }),
                on_always_allow: Some(Rc::new(move |cx| {
                    let _ = e_always.update(cx, |v, cx| {
                        v.resolve_tool(msg_ix, call_ix, true, true, cx)
                    });
                })),
                on_deny: Rc::new(move |cx| {
                    let _ = e_deny.update(cx, |v, cx| {
                        v.resolve_tool(msg_ix, call_ix, false, false, cx)
                    });
                }),
                on_stop: Rc::new(move |cx| {
                    let _ = e_stop.update(cx, |v, cx| v.stop_tool_call(msg_ix, call_ix, cx));
                }),
            },
            window,
            cx,
        )
    }
}

impl Drop for BlockAgentView {
    fn drop(&mut self) {
        self.stop_streams();
        for (_, manager) in self.tunnel_managers.drain() {
            if !manager.list().is_empty() {
                crabport_ssh::TOKIO.block_on(manager.stop_all());
            }
        }
    }
}

impl Render for BlockAgentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_scroll_bottom {
            self.pending_scroll_bottom = false;
            self.outer_scroll.scroll_to_bottom();
            let scroll = self.outer_scroll.clone();
            window.defer(cx, move |_w, _cx| {
                scroll.scroll_to_bottom();
            });
        }
        let pane_id = self.pane_id;
        let block_id = self.block_id;
        let handle = cx.entity().clone();
        let weak = cx.entity().downgrade();
        let md_style = conversation_md_style(cx);
        let terminals: Vec<TerminalDescriptor> = snapshot_tab_terminals(&self.session, cx)
            .into_iter()
            .map(|(_, d, _)| d)
            .collect();

        let mut thread = div().w_full().min_w_0().flex().flex_col().gap_2p5();
        let search_query = self.search.query.clone();
        let search_active = !search_query.is_empty();
        let filter_only = search_active && self.search.filter_only;
        let active_occ = self.search.active_occ;
        let mut occ_cursor = 0usize;
        let mut matched_turn_count = 0usize;
        let total_turn_count = self.messages.len();
        let mut user_turn_seen = 0usize;

        let match_ring = |is_active: bool, match_count: usize| -> (Hsla, Hsla, SharedString) {
            let border_col: Hsla = if is_active {
                rgba((term_yellow() << 8) | 0xCC).into()
            } else {
                rgba((term_yellow() << 8) | 0x55).into()
            };
            let bg_col: Hsla = if is_active {
                rgba((term_yellow() << 8) | 0x16).into()
            } else {
                rgba((term_yellow() << 8) | 0x0A).into()
            };
            (border_col, bg_col, format!("{match_count}").into())
        };

        let mut turn_elements: Vec<AnyElement> = Vec::with_capacity(self.messages.len());

        for (msg_ix, msg) in self.messages.iter().enumerate() {
            match msg.role {
                TurnRole::User => {
                    let is_followup = user_turn_seen > 0;
                    user_turn_seen += 1;
                    let turn_matches = if search_active {
                        find_case_insensitive_ranges(msg.content.as_ref(), &search_query).len()
                    } else {
                        0
                    };
                    let turn_start_occ = occ_cursor;
                    occ_cursor += turn_matches;
                    let turn_is_active = active_occ
                        .is_some_and(|a| a >= turn_start_occ && a < turn_start_occ + turn_matches);
                    if turn_matches > 0 {
                        matched_turn_count += 1;
                    }
                    if filter_only && turn_matches == 0 {
                        continue;
                    }
                    let mut user_col = div().w_full().min_w_0().flex().flex_col().gap_1p5();
                    if is_followup && !filter_only {
                        user_col = user_col.child(
                            div()
                                .w_full()
                                .pt_1()
                                .border_t_1()
                                .border_color(rgba((border() << 8) | 0x45)),
                        );
                    }
                    if !msg.context_chips.is_empty() {
                        let chips = div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_1()
                            .children(msg.context_chips.iter().map(|chip| {
                                let (icon_path, accent, bg_alpha, border_alpha) = if chip.is_agent {
                                    ("icons/sparkles.svg", AGENT_PINK, 0x1E, 0x5A)
                                } else {
                                    ("icons/square-terminal.svg", term_cyan(), 0x18, 0x4E)
                                };
                                div()
                                    .max_w(px(220.0))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(RADIUS_SM)
                                    .bg(rgba((accent << 8) | bg_alpha))
                                    .border_1()
                                    .border_color(rgba((accent << 8) | border_alpha))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        svg()
                                            .path(icon_path)
                                            .size(px(10.5))
                                            .flex_shrink_0()
                                            .text_color(rgb(accent)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(TerminalView::mono_font_family())
                                            .text_size(px(10.5))
                                            .text_color(rgb(text_primary()))
                                            .child(chip.label.clone()),
                                    )
                            }));
                        user_col = user_col.child(chips);
                    }
                    // The initial single-line short prompt is already shown
                    // verbatim in the `/agent` block header right above; only
                    // render an inline user bubble for follow-ups, multi-line /
                    // long prompts, prompts with attached context chips, or
                    // when a search match hits this prompt.
                    let (file_badges, body_text) =
                        crate::views::panel::ai::parse_local_file_links(msg.content.as_ref());
                    let show_inline_bubble = is_followup
                        || !msg.context_chips.is_empty()
                        || !file_badges.is_empty()
                        || msg.content.contains('\n')
                        || msg.content.chars().count() > 80
                        || turn_matches > 0;
                    if show_inline_bubble {
                        let (b_border, b_bg) = if turn_matches > 0 {
                            let (bc, bg, _) = match_ring(turn_is_active, turn_matches);
                            (bc, bg)
                        } else {
                            (
                                rgba((border() << 8) | 0x66).into(),
                                rgba((surface_hover() << 8) | 0xB8).into(),
                            )
                        };
                        let mut bubble = div()
                            .w_full()
                            .px_3()
                            .py_1p5()
                            .rounded(RADIUS_MD)
                            .bg(b_bg)
                            .border_1()
                            .border_color(b_border)
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .text_size(px(CONVERSATION_TEXT_SIZE));
                        if !file_badges.is_empty() {
                            bubble = bubble.child(crate::views::panel::ai::render_file_badge_strip(
                                &format!("blk-agent-{pane_id}-{block_id}-uf-{msg_ix}"),
                                &file_badges,
                            ));
                        }
                        if !body_text.is_empty() {
                            bubble = bubble.child(
                                TextView::markdown(
                                    ElementId::Name(
                                        format!("blk-agent-{pane_id}-{block_id}-u-{msg_ix}")
                                            .into(),
                                    ),
                                    SharedString::from(body_text),
                                )
                                .selectable(true)
                                .h_auto()
                                .style(md_style.clone()),
                            );
                        }
                        user_col = user_col.child(div().w_full().max_w(px(680.0)).child(bubble));
                    }
                    turn_elements.push(user_col.into_any_element());
                }
                TurnRole::Summary => {
                    let turn_matches = if search_active {
                        find_case_insensitive_ranges(msg.content.as_ref(), &search_query).len()
                    } else {
                        0
                    };
                    let turn_start_occ = occ_cursor;
                    occ_cursor += turn_matches;
                    let turn_is_active = active_occ
                        .is_some_and(|a| a >= turn_start_occ && a < turn_start_occ + turn_matches);
                    if turn_matches > 0 {
                        matched_turn_count += 1;
                    }
                    if filter_only && turn_matches == 0 {
                        continue;
                    }
                    let h = weak.clone();
                    let expanded = msg.reasoning_expanded || turn_matches > 0;
                    let mut el = div().w_full().min_w_0().child(animated_disclosure(
                        format!("blk-agent-{pane_id}-{block_id}-sum-{msg_ix}"),
                        "icons/history.svg",
                        t!("ai_panel.context_summary").to_string(),
                        msg.content.clone(),
                        expanded,
                        move |cx| {
                            let _ = h.update(cx, |v, cx| v.toggle_thinking(msg_ix, cx));
                        },
                        &md_style,
                        window,
                        cx,
                    ));
                    if turn_matches > 0 {
                        let (bc, bg, _) = match_ring(turn_is_active, turn_matches);
                        el = el
                            .px_2()
                            .py_1()
                            .rounded(RADIUS_SM)
                            .bg(bg)
                            .border_1()
                            .border_color(bc);
                    }
                    turn_elements.push(el.into_any_element());
                }
                TurnRole::Assistant => {
                    let think_matches = if search_active && !msg.reasoning.trim().is_empty() {
                        find_case_insensitive_ranges(msg.reasoning.as_ref(), &search_query).len()
                    } else {
                        0
                    };
                    let think_start = occ_cursor;
                    occ_cursor += think_matches;
                    let think_active = active_occ
                        .is_some_and(|a| a >= think_start && a < think_start + think_matches);

                    let content_matches = if search_active && !msg.content.trim().is_empty() {
                        find_case_insensitive_ranges(msg.content.as_ref(), &search_query).len()
                    } else {
                        0
                    };
                    let content_start = occ_cursor;
                    occ_cursor += content_matches;
                    let content_active = active_occ
                        .is_some_and(|a| a >= content_start && a < content_start + content_matches);

                    let mut tool_match_info: Vec<(usize, bool, bool)> =
                        Vec::with_capacity(msg.tool_calls.len());
                    let mut total_tool_matches = 0usize;
                    for call in &msg.tool_calls {
                        let m = if search_active {
                            Self::count_tool_call_matches(call, &search_query)
                        } else {
                            0
                        };
                        let res_has_match = search_active
                            && call.result.as_deref().is_some_and(|r| {
                                !find_case_insensitive_ranges(r, &search_query).is_empty()
                            });
                        let start = occ_cursor;
                        occ_cursor += m;
                        let is_act = active_occ.is_some_and(|a| a >= start && a < start + m);
                        total_tool_matches += m;
                        tool_match_info.push((m, is_act, res_has_match));
                    }

                    let turn_total_matches = think_matches + content_matches + total_tool_matches;
                    if turn_total_matches > 0 {
                        matched_turn_count += 1;
                    }
                    if filter_only && turn_total_matches == 0 {
                        continue;
                    }

                    let mut block_col = div().w_full().min_w_0().flex().flex_col().gap_2();
                    if !msg.reasoning.trim().is_empty()
                        && (!filter_only || think_matches > 0)
                    {
                        let expanded = msg.reasoning_expanded || think_matches > 0;
                        let h = weak.clone();
                        let mut think_el = div().w_full().min_w_0().child(animated_disclosure(
                            format!("blk-agent-{pane_id}-{block_id}-think-{msg_ix}"),
                            "icons/sparkles.svg",
                            t!("ai_panel.thinking").to_string(),
                            msg.reasoning.clone(),
                            expanded,
                            move |cx| {
                                let _ = h.update(cx, |v, cx| v.toggle_thinking(msg_ix, cx));
                            },
                            &md_style,
                            window,
                            cx,
                        ));
                        if think_matches > 0 {
                            let (bc, bg, _) = match_ring(think_active, think_matches);
                            think_el = think_el
                                .px_2()
                                .py_1()
                                .rounded(RADIUS_SM)
                                .bg(bg)
                                .border_1()
                                .border_color(bc);
                        }
                        block_col = block_col.child(think_el);
                    }
                    if !msg.content.trim().is_empty()
                        && (!filter_only || content_matches > 0)
                    {
                        let mut reply_el = div()
                            .w_full()
                            .min_w_0()
                            .text_size(px(CONVERSATION_TEXT_SIZE))
                            .child(
                                TextView::markdown(
                                    ElementId::Name(
                                        format!("blk-agent-{pane_id}-{block_id}-a-{msg_ix}").into(),
                                    ),
                                    msg.content.clone(),
                                )
                                .selectable(true)
                                .h_auto()
                                .style(md_style.clone()),
                            );
                        if content_matches > 0 {
                            let (bc, bg, badge) = match_ring(content_active, content_matches);
                            reply_el = div()
                                .w_full()
                                .min_w_0()
                                .px_2p5()
                                .py_1p5()
                                .rounded(RADIUS_SM)
                                .bg(bg)
                                .border_1()
                                .border_color(bc)
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .justify_end()
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py(px(1.0))
                                                .rounded(RADIUS_SM)
                                                .bg(rgba((term_yellow() << 8)
                                                    | if content_active { 0x44 } else { 0x22 }))
                                                .text_size(px(10.0))
                                                .text_color(rgb(term_yellow()))
                                                .child(badge),
                                        ),
                                )
                                .child(reply_el);
                        }
                        block_col = block_col.child(reply_el);
                    }
                    for (call_ix, call) in msg.tool_calls.iter().enumerate() {
                        let (t_matches, t_active, res_has_match) = tool_match_info[call_ix];
                        if filter_only && t_matches == 0 {
                            continue;
                        }
                        // Temporarily show output expanded when a search hit
                        // resides inside this tool card's output.
                        let card_state = if res_has_match && !call.expanded {
                            let mut cloned = (**call).clone();
                            cloned.expanded = true;
                            Rc::new(cloned)
                        } else {
                            Rc::clone(call)
                        };
                        let card_el = self.render_tool_card(
                            msg_ix,
                            call_ix,
                            card_state,
                            &terminals,
                            &md_style,
                            &weak,
                            window,
                            cx,
                        );
                        if t_matches > 0 {
                            let (bc, _, _) = match_ring(t_active, t_matches);
                            block_col = block_col.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .rounded(RADIUS_MD)
                                    .border_1()
                                    .border_color(bc)
                                    .child(card_el),
                            );
                        } else {
                            block_col = block_col.child(card_el);
                        }
                    }
                    turn_elements.push(block_col.into_any_element());
                }
            }
        }

        if filter_only {
            thread = thread.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(10.5))
                    .text_color(rgb(input_border_focused()))
                    .truncate()
                    .child(
                        t!(
                            "terminal.blocks_search_matched_lines",
                            matched = matched_turn_count,
                            total = total_turn_count
                        )
                        .to_string(),
                    ),
            );
        }
        for el in turn_elements {
            thread = thread.child(el);
        }

        if self.stream.is_some() || self.finish_pending.is_some() {
            thread = thread.child(streaming_block(
                format!("blk-agent-{pane_id}-{block_id}-stream"),
                SharedString::new(self.stream_reasoning.as_str()),
                SharedString::new(self.stream_buf.as_str()),
                self.stream.is_some(),
            ));
        }

        // Queued follow-up inputs submitted from the bottom composer while busy.
        let queue_el: Option<AnyElement> = if self.queue.is_empty() {
            None
        } else {
            let mut col = div().w_full().flex().flex_col().gap_1();
            for (idx, q_item) in self.queue.iter().enumerate() {
                let h_del = handle.clone();
                col = col.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .rounded(RADIUS_SM)
                        .bg(rgba((surface_hover() << 8) | 0x80))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_1p5()
                        .child(
                            svg()
                                .path("icons/clock.svg")
                                .size(px(11.0))
                                .text_color(rgb(text_muted()))
                                .flex_shrink_0(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(text_primary()))
                                .child(q_item.display_text.clone()),
                        )
                        .child(
                            Button::new(ElementId::Name(
                                format!("blk-agent-{pane_id}-{block_id}-qdel-{idx}").into(),
                            ))
                            .icon("icons/x.svg")
                            .icon_color(text_muted())
                            .size_5()
                            .flex_shrink_0()
                            .centered(true)
                            .on_click(move |_e, _w, cx| {
                                cx.stop_propagation();
                                h_del.update(cx, |v, cx| {
                                    if idx < v.queue.len() {
                                        v.queue.remove(idx);
                                        cx.notify();
                                    }
                                });
                            }),
                        ),
                );
            }
            Some(col.into_any_element())
        };

        let on_focused_click = self.on_focused.clone();
        let focus_handle = self.focus_handle.clone();
        let focus_for_click = focus_handle.clone();
        div()
            .w_full()
            .min_w_0()
            .px_3()
            .pb_2p5()
            .pt(if self.search.bar_open {
                px(44.0)
            } else {
                px(10.0)
            })
            .flex()
            .flex_col()
            .gap_2()
            .track_focus(&focus_handle)
            .on_mouse_down(MouseButton::Left, move |_e, window, cx| {
                // Move focus out of the bottom composer `TextareaState` so
                // `Cmd/Ctrl+C` copies selected Agent output instead of being
                // intercepted by the empty composer, without clobbering any
                // child `SelectableText` / `TextView` that already focused itself.
                // Do NOT call `cx.stop_propagation()`: `gpui-component`'s
                // `TextView::markdown(...).selectable(true)` relies on
                // `MouseDownEvent` bubbling up to `Root`'s `TextSelection`
                // handler to begin drag / double-click / triple-click selection.
                if !focus_for_click.contains_focused(window, cx) && !window.default_prevented() {
                    window.focus(&focus_for_click, cx);
                }
                if let Some(cb) = on_focused_click.clone() {
                    cb(cx);
                }
            })
            .child(thread)
            .when_some(queue_el, |el, q| el.child(q))
            .when_some(self.status_note.clone(), |el, note| {
                el.child(
                    SelectableText::new(
                        ElementId::Name(format!("blk-agent-{pane_id}-{block_id}-status").into()),
                        note,
                    )
                    .size(px(12.0))
                    .color(text_muted()),
                )
            })
            .when_some(self.error.clone(), |el, err| {
                el.child(
                    SelectableText::new(
                        ElementId::Name(format!("blk-agent-{pane_id}-{block_id}-err").into()),
                        err,
                    )
                    .size(px(12.0))
                    .color(input_border_error()),
                )
            })
    }
}
