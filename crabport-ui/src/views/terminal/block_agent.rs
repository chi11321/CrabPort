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

use crabport_agent::limits::EXEC_CAPTURE_TIMEOUT;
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
use rust_i18n::t;

use crate::ai;
use crate::color::*;
use crate::components::button::Button;
use crate::motion::{RADIUS_MD, RADIUS_SM};
use crate::views::panel::ai::{
    AiSession, COMPACT_AT, COMPACT_KEEP, CONVERSATION_TEXT_SIZE, FALLBACK_CONTEXT_WINDOW,
    PaneSnapshot, SelectableText, ToolCallState, ToolDecision, UiAgentSession,
    cached_model_catalog, code_fence, command_block, conversation_md_style, format_elapsed,
    loading_spinner, new_session_id, snapshot_tab_terminals, state_icon, streaming_block,
    thinking_body, thinking_header_label, tool_accent, tool_card_field, tool_result_table,
    tool_title, user_bubble,
};
use crate::views::terminal::TerminalView;
use crate::views::terminal::blocks::is_scroll_handle_at_bottom;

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
            on_status_changed,
            on_focused,
        }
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
    fn render_tool_card(
        &self,
        msg_ix: usize,
        call_ix: usize,
        state: Rc<ToolCallState>,
        terminals: &[TerminalDescriptor],
        md_style: &TextViewStyle,
        entity: &WeakEntity<Self>,
    ) -> AnyElement {
        let pane_id = self.pane_id;
        let block_id = self.block_id;
        let name = state.call.name.clone();
        let kind = ToolKind::of(&name);
        let title = tool_title(&name);
        let accent = tool_accent(&name);
        let is_execute = matches!(kind, ToolKind::ExecCapture | ToolKind::Run);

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

        let elapsed: Option<String> = if state.running {
            state.started_at.map(|s| format_elapsed(s.elapsed()))
        } else {
            state
                .ran_for
                .filter(|d| *d >= Duration::from_secs(1))
                .map(format_elapsed)
        };

        let collapsible = !state.running && state.decision != ToolDecision::Pending;
        let expanded = state.expanded || !collapsible;
        let id_prefix = format!("blk-agent-{pane_id}-{block_id}-tool-{msg_ix}-{call_ix}");
        let chevron_group: SharedString = format!("{id_prefix}-grp").into();

        let header = div()
            .id(ElementId::Name(format!("{id_prefix}-hdr").into()))
            .group(chevron_group.clone())
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .when(collapsible, |el| {
                let ent = entity.clone();
                el.cursor_pointer().on_click(move |_e, _w, cx| {
                    cx.stop_propagation();
                    let _ = ent.update(cx, |v, cx| v.toggle_tool_card(msg_ix, call_ix, cx));
                })
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        svg()
                            .path("icons/sparkles.svg")
                            .size(px(12.0))
                            .text_color(rgb(accent)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(accent))
                            .child(title),
                    )
                    .when(state.decision == ToolDecision::Pending, |el| {
                        el.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded(RADIUS_SM)
                                .bg(rgba((term_yellow() << 8) | 0x26))
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(term_yellow()))
                                .child(t!("terminal.blocks_agent_needs_approval").to_string()),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .children(elapsed.map(|label| {
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .font_family(TerminalView::mono_font_family())
                            .child(label)
                    }))
                    .when(!state.running, |el| {
                        el.when_some(state_icon(&state.decision, false), |el, (path, col)| {
                            el.child(svg().path(path).size(px(14.0)).text_color(rgb(col)))
                        })
                    })
                    .when(state.running, |el| {
                        el.child(loading_spinner(
                            ElementId::Name(format!("{id_prefix}-spin").into()),
                            14.0,
                            text_muted(),
                        ))
                    })
                    .when(collapsible, |el| {
                        el.child(
                            div()
                                .id(ElementId::Name(format!("{id_prefix}-chev").into()))
                                .opacity(0.55)
                                .group_hover(chevron_group, |s| s.opacity(1.0))
                                .child(
                                    svg()
                                        .path("icons/chevron-down.svg")
                                        .size(px(12.0))
                                        .text_color(rgb(text_muted()))
                                        .with_transformation(Transformation::rotate(radians(
                                            if expanded { std::f32::consts::PI } else { 0.0 },
                                        ))),
                                ),
                        )
                    }),
            );

        let mut body = div().flex().flex_col().gap_1().w_full();
        if let Some(target_label) = target_terminal {
            body = body.child(tool_card_field(
                t!("ai_panel.tool_field_terminal").as_ref(),
                target_label,
                true,
            ));
        }

        if is_execute {
            let command = state.arg_str("command").unwrap_or("");
            let expected = state.arg_str("expected").unwrap_or("");
            body = body
                .child(tool_card_field(
                    t!("ai_panel.tool_field_path").as_ref(),
                    cwd.map(str::to_string)
                        .unwrap_or_else(|| t!("ai_panel.tool_field_path_unknown").to_string()),
                    false,
                ))
                .child(command_block(id_prefix.clone(), command.to_string()));
            if !expected.is_empty() {
                body = body.child(tool_card_field(
                    t!("ai_panel.tool_field_expected").as_ref(),
                    expected.to_string(),
                    false,
                ));
            }
        } else {
            let purpose = state.arg_str("purpose").unwrap_or("");
            match kind {
                ToolKind::TerminalRead => {
                    if name != "terminal_list" {
                        let lines = state.arg_u64("lines").unwrap_or(200);
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_read").as_ref(),
                            t!("ai_panel.tool_field_read_lines", lines = lines).to_string(),
                            false,
                        ));
                    }
                }
                ToolKind::Fetch => {
                    body = body.child(tool_card_field(
                        t!("ai_panel.tool_field_url").as_ref(),
                        state.arg_str("url").unwrap_or("").to_string(),
                        true,
                    ));
                    if let Some(proxy) = state.arg_str("proxy") {
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_proxy").as_ref(),
                            proxy.to_string(),
                            true,
                        ));
                    }
                    if let Some(method) = state.arg_str("method")
                        && !method.eq_ignore_ascii_case("GET")
                    {
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_method").as_ref(),
                            method.to_string(),
                            false,
                        ));
                    }
                    if let Some(req_body) = state.arg_str("body") {
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_body").as_ref(),
                            req_body.to_string(),
                            true,
                        ));
                    }
                    if let Some(expected) = state.arg_str("expected")
                        && !expected.is_empty()
                    {
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_expected").as_ref(),
                            expected.to_string(),
                            false,
                        ));
                    }
                }
                ToolKind::LocalFs => {
                    let label = if name == "read_file" {
                        t!("ai_panel.tool_field_local_file")
                    } else {
                        t!("ai_panel.tool_field_local_dir")
                    };
                    body = body.child(tool_card_field(
                        label.as_ref(),
                        state.arg_str("path").unwrap_or("").to_string(),
                        true,
                    ));
                }
                ToolKind::Tunnel => {
                    if let Some(t_desc) = tunnel {
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_tunnel").as_ref(),
                            t_desc,
                            false,
                        ));
                    }
                    if name == "tunnel_create" {
                        let kind_arg = state.arg_str("kind").unwrap_or("dynamic");
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_tunnel_kind").as_ref(),
                            kind_arg.to_string(),
                            false,
                        ));
                        let bind = format!(
                            "{}:{}",
                            state.arg_str("bind_addr").unwrap_or("127.0.0.1"),
                            state.arg_u64("bind_port").unwrap_or(0)
                        );
                        body = body.child(tool_card_field(
                            t!("ai_panel.tool_field_bind").as_ref(),
                            bind,
                            true,
                        ));
                        if kind_arg != "dynamic" {
                            let target = format!(
                                "{}:{}",
                                state.arg_str("target_host").unwrap_or("?"),
                                state.arg_u64("target_port").unwrap_or(0)
                            );
                            body = body.child(tool_card_field(
                                t!("ai_panel.tool_field_target").as_ref(),
                                target,
                                true,
                            ));
                        }
                        if let Some(expected) = state.arg_str("expected")
                            && !expected.is_empty()
                        {
                            body = body.child(tool_card_field(
                                t!("ai_panel.tool_field_expected").as_ref(),
                                expected.to_string(),
                                false,
                            ));
                        }
                    }
                }
                ToolKind::Sftp => {
                    let (label, value) = match name.as_str() {
                        "sftp_list" => (
                            t!("ai_panel.tool_field_remote_dir"),
                            state.arg_str("path").unwrap_or("").to_string(),
                        ),
                        "sftp_download" => (
                            t!("ai_panel.tool_field_remote_path"),
                            state.arg_str("remote_path").unwrap_or("").to_string(),
                        ),
                        _ => (
                            t!("ai_panel.tool_field_local_path"),
                            state.arg_str("local_path").unwrap_or("").to_string(),
                        ),
                    };
                    body = body.child(tool_card_field(label.as_ref(), value, true));
                    let second = match name.as_str() {
                        "sftp_download" => Some((
                            t!("ai_panel.tool_field_local_path"),
                            state.arg_str("local_path").unwrap_or("").to_string(),
                        )),
                        "sftp_upload" => Some((
                            t!("ai_panel.tool_field_remote_path"),
                            state.arg_str("remote_path").unwrap_or("").to_string(),
                        )),
                        _ => None,
                    };
                    if let Some((lbl, val)) = second {
                        body = body.child(tool_card_field(lbl.as_ref(), val, true));
                    }
                }
                ToolKind::ExecCapture | ToolKind::Run | ToolKind::Unknown => {}
            }
            if !purpose.is_empty() {
                body = body.child(tool_card_field(
                    t!("ai_panel.tool_field_purpose").as_ref(),
                    purpose.to_string(),
                    false,
                ));
            }
        }

        if state.args.is_none() {
            body = body.child(
                SelectableText::new(
                    ElementId::Name(format!("{id_prefix}-bad-args").into()),
                    t!("ai_panel.tool_bad_args").to_string(),
                )
                .size(px(12.0))
                .color(input_border_error()),
            );
        }

        if state.cancelled {
            let caption = match kind {
                ToolKind::ExecCapture => t!("ai_panel.tool_capture_cancelled").to_string(),
                _ => t!("ai_panel.tool_run_cancelled").to_string(),
            };
            body = body.child(
                SelectableText::new(
                    ElementId::Name(format!("{id_prefix}-cancelled").into()),
                    caption,
                )
                .size(px(12.0))
                .color(text_muted()),
            );
        } else if state.timed_out {
            body = body.child(
                SelectableText::new(
                    ElementId::Name(format!("{id_prefix}-timeout").into()),
                    t!(
                        "ai_panel.tool_capture_timed_out",
                        secs = EXEC_CAPTURE_TIMEOUT.as_secs()
                    )
                    .to_string(),
                )
                .size(px(12.0))
                .color(term_yellow()),
            );
        } else if let Some(code) = state.exit_code.filter(|code| *code != 0) {
            body = body.child(
                SelectableText::new(
                    ElementId::Name(format!("{id_prefix}-exit").into()),
                    t!("ai_panel.tool_exit_code", code = code.to_string()).to_string(),
                )
                .size(px(12.0))
                .color(term_red()),
            );
        }

        match state.decision {
            ToolDecision::Pending => {
                let h_deny = entity.clone();
                let h_always = entity.clone();
                let h_allow = entity.clone();
                body = body.child(
                    div()
                        .pt_1()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_1p5()
                        .justify_end()
                        .child(
                            Button::new(ElementId::Name(format!("{id_prefix}-deny").into()))
                                .child(t!("ai_panel.tool_deny").to_string())
                                .w_auto()
                                .px_2()
                                .centered(true)
                                .on_click(move |_e, _w, cx| {
                                    cx.stop_propagation();
                                    let _ = h_deny.update(cx, |v, cx| {
                                        v.resolve_tool(msg_ix, call_ix, false, false, cx)
                                    });
                                }),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("{id_prefix}-always").into()))
                                .child(t!("terminal.blocks_agent_always_allow").to_string())
                                .w_auto()
                                .px_2()
                                .centered(true)
                                .on_click(move |_e, _w, cx| {
                                    cx.stop_propagation();
                                    let _ = h_always.update(cx, |v, cx| {
                                        v.resolve_tool(msg_ix, call_ix, true, true, cx)
                                    });
                                }),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("{id_prefix}-allow").into()))
                                .child(t!("ai_panel.tool_allow").to_string())
                                .primary()
                                .w_auto()
                                .px_2()
                                .centered(true)
                                .on_click(move |_e, _w, cx| {
                                    cx.stop_propagation();
                                    let _ = h_allow.update(cx, |v, cx| {
                                        v.resolve_tool(msg_ix, call_ix, true, false, cx)
                                    });
                                }),
                        ),
                );
            }
            ToolDecision::Allowed | ToolDecision::Denied | ToolDecision::Unavailable => {
                let result = state
                    .result
                    .clone()
                    .unwrap_or_else(|| t!("ai_panel.tool_exec_running").to_string());
                let result_view: AnyElement = match &state.table {
                    Some(table) if !table.rows.is_empty() => {
                        tool_result_table(table, format!("{id_prefix}-tbl"))
                    }
                    _ if result.trim().is_empty() => div().into_any_element(),
                    _ => {
                        let border_color = match state.decision {
                            ToolDecision::Allowed => rgb(border()),
                            _ => rgba((term_red() << 8) | 0x66),
                        };
                        div()
                            .w_full()
                            .text_size(px(CONVERSATION_TEXT_SIZE))
                            .border_l_1()
                            .border_color(border_color)
                            .pl_2()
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
                body = body.child(result_view);
                if state.running {
                    let red = term_red();
                    let h = entity.clone();
                    body = body.child(
                        div().flex().flex_row().justify_end().child(
                            Button::new(ElementId::Name(format!("{id_prefix}-stop").into()))
                                .icon("icons/square.svg")
                                .icon_color(red)
                                .bg((red << 8) | 0x33)
                                .bg_hover((red << 8) | 0x4d)
                                .bg_selected((red << 8) | 0x66)
                                .border_color((red << 8) | 0x99)
                                .size_6()
                                .centered(true)
                                .on_click(move |_e, _w, cx| {
                                    cx.stop_propagation();
                                    let _ = h.update(cx, |v, cx| {
                                        v.stop_tool_call(msg_ix, call_ix, cx)
                                    });
                                }),
                        ),
                    );
                }
            }
        }

        div()
            .w_full()
            .rounded(RADIUS_MD)
            .border_1()
            .border_color(rgba((accent << 8) | 0x66))
            .bg(rgba((accent << 8) | 0x14))
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .text_size(px(CONVERSATION_TEXT_SIZE))
            .child(header)
            .when(expanded, |el| el.child(body))
            .into_any_element()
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
        let mut user_turn_seen = 0usize;

        for (msg_ix, msg) in self.messages.iter().enumerate() {
            match msg.role {
                TurnRole::User => {
                    let is_followup = user_turn_seen > 0;
                    user_turn_seen += 1;
                    if is_followup {
                        thread = thread.child(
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
                                let accent = if chip.is_agent {
                                    term_magenta()
                                } else {
                                    term_cyan()
                                };
                                let icon_path = if chip.is_agent {
                                    "icons/sparkles.svg"
                                } else {
                                    "icons/square-terminal.svg"
                                };
                                div()
                                    .max_w(px(220.0))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(RADIUS_SM)
                                    .bg(rgba((accent << 8) | 0x1C))
                                    .border_1()
                                    .border_color(rgba((accent << 8) | 0x4D))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        svg()
                                            .path(icon_path)
                                            .size(px(10.0))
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
                        thread = thread.child(chips);
                    }
                    thread = thread.child(user_bubble(
                        msg.content.clone(),
                        format!("blk-agent-{pane_id}-{block_id}-u-{msg_ix}"),
                        &md_style,
                        window,
                        cx,
                    ));
                }
                TurnRole::Summary => {
                    let h = weak.clone();
                    let expanded = msg.reasoning_expanded;
                    let mut col = div().flex().flex_col().gap_1().w_full().child(
                        div()
                            .id(ElementId::Name(
                                format!("blk-agent-{pane_id}-{block_id}-sum-hdr-{msg_ix}").into(),
                            ))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .cursor_pointer()
                            .on_click(move |_e, _w, cx| {
                                cx.stop_propagation();
                                let _ = h.update(cx, |v, cx| v.toggle_thinking(msg_ix, cx));
                            })
                            .child(
                                svg()
                                    .path("icons/history.svg")
                                    .size(px(12.0))
                                    .text_color(rgb(text_muted())),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(text_muted()))
                                    .child(t!("ai_panel.context_summary").to_string()),
                            ),
                    );
                    if expanded {
                        col = col.child(
                            div()
                                .ml_1p5()
                                .pl_3()
                                .border_l_1()
                                .border_color(rgb(border()))
                                .text_xs()
                                .text_color(rgb(text_muted()))
                                .child(
                                    TextView::markdown(
                                        ElementId::Name(
                                            format!("blk-agent-{pane_id}-{block_id}-sum-{msg_ix}")
                                                .into(),
                                        ),
                                        msg.content.clone(),
                                    )
                                    .selectable(true)
                                    .h_auto()
                                    .style(md_style.clone()),
                                ),
                        );
                    }
                    thread = thread.child(col);
                }
                TurnRole::Assistant => {
                    let mut block_col = div().w_full().min_w_0().flex().flex_col().gap_2();
                    if !msg.reasoning.is_empty() {
                        let expanded = msg.reasoning_expanded;
                        let h = weak.clone();
                        let grp: SharedString =
                            format!("blk-agent-{pane_id}-{block_id}-tgrp-{msg_ix}").into();
                        let think_hdr = div()
                            .id(ElementId::Name(
                                format!("blk-agent-{pane_id}-{block_id}-thdr-{msg_ix}").into(),
                            ))
                            .group(grp.clone())
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .cursor_pointer()
                            .on_click(move |_e, _w, cx| {
                                cx.stop_propagation();
                                let _ = h.update(cx, |v, cx| v.toggle_thinking(msg_ix, cx));
                            })
                            .child(thinking_header_label())
                            .child(
                                div()
                                    .id(ElementId::Name(
                                        format!("blk-agent-{pane_id}-{block_id}-tchev-{msg_ix}")
                                            .into(),
                                    ))
                                    .opacity(0.55)
                                    .group_hover(grp, |s| s.opacity(1.0))
                                    .child(
                                        svg()
                                            .path("icons/chevron-down.svg")
                                            .size(px(12.0))
                                            .text_color(rgb(text_muted()))
                                            .with_transformation(Transformation::rotate(radians(
                                                if expanded { std::f32::consts::PI } else { 0.0 },
                                            ))),
                                    ),
                            );
                        let mut think_col = div().flex().flex_col().w_full().child(think_hdr);
                        if expanded {
                            think_col = think_col.child(thinking_body(
                                msg.reasoning.clone(),
                                format!("blk-agent-{pane_id}-{block_id}-think-{msg_ix}"),
                                &md_style,
                                window,
                                cx,
                            ));
                        }
                        block_col = block_col.child(think_col);
                    }
                    if !msg.content.is_empty() {
                        block_col = block_col.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(CONVERSATION_TEXT_SIZE))
                                .child(
                                    TextView::markdown(
                                        ElementId::Name(
                                            format!("blk-agent-{pane_id}-{block_id}-a-{msg_ix}")
                                                .into(),
                                        ),
                                        msg.content.clone(),
                                    )
                                    .selectable(true)
                                    .h_auto()
                                    .style(md_style.clone()),
                                ),
                        );
                    }
                    for (call_ix, call) in msg.tool_calls.iter().enumerate() {
                        block_col = block_col.child(self.render_tool_card(
                            msg_ix,
                            call_ix,
                            Rc::clone(call),
                            &terminals,
                            &md_style,
                            &weak,
                        ));
                    }
                    thread = thread.child(block_col);
                }
            }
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
            .py_2p5()
            .flex()
            .flex_col()
            .gap_2()
            .track_focus(&focus_handle)
            .on_mouse_down(MouseButton::Left, move |_e, window, cx| {
                // Move focus out of the bottom composer `TextareaState` so
                // `Cmd/Ctrl+C` copies selected Agent output instead of being
                // intercepted by the empty composer, without clobbering any
                // child `SelectableText` / `TextView` that already focused itself.
                if !focus_for_click.contains_focused(window, cx) {
                    window.focus(&focus_for_click, cx);
                }
                if let Some(cb) = on_focused_click.clone() {
                    cb(cx);
                }
                cx.stop_propagation();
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
