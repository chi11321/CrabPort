use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::transition::Transition;
use parking_lot::Mutex;
use crabport_core::t;
use tokio::sync::oneshot;

use crabport_ssh::backend::{HostKeyInfo, HostKeyVerifier};
use crabport_terminal::terminal::RemoteStatus;

use crate::color::{input_border_focused, term_bg, term_fg, term_green, term_red, term_yellow};
use crate::components::button::Button;
use crate::components::progress::{
    RailState, connection_beacon_animated, connection_shimmer_rail_animated, shimmer_text_rgba,
};
use crate::motion::{EASE_FLUID, EASE_STANDARD, Spring};

/// Gentle, unhurried fade-out for the SSH connecting screen once connected.
/// Uses `EASE_STANDARD` (bell-shaped) instead of front-loaded `EASE_OUT` so
/// opacity doesn't plunge to near-zero in the first 150ms.
const OVERLAY_FADE_OUT: Duration = Duration::from_millis(360);
/// Smooth height-unfold duration when a new log row or action button appears.
const LOG_ROW_HEIGHT_ENTER: Duration = Duration::from_millis(240);
/// Crisp lightly-underdamped spring (`zeta ≈ 0.74`, ~3% tactile settle) for
/// newly added connection log lines, status transitions, and the reconnect CTA.
const SPRING_LOG_ROW: Spring = Spring::new(360.0, 28.0);

/// A single log entry shown on the connection overlay.
#[derive(Debug, Clone)]
pub struct ConnectionLogEntry {
    pub message: String,
    pub level: ConnectionLogLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionLogLevel {
    Info,
    Success,
    Warning,
    Error,
}

impl ConnectionLogLevel {
    pub fn color(&self) -> u32 {
        match self {
            Self::Info => term_fg(),
            Self::Success => term_green(),
            Self::Warning => term_yellow(),
            Self::Error => term_red(),
        }
    }

    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Info => "  ",
            Self::Success => "✓ ",
            Self::Warning => "⚠ ",
            Self::Error => "✗ ",
        }
    }
}

/// Shared state for the connection overlay.
/// Stored inside `TerminalView` so both the wakeup listener and the render method
/// can update / read it.
pub struct ConnectionOverlayState {
    /// Collected log entries.
    pub logs: Vec<ConnectionLogEntry>,
    /// The last observed remote status.
    pub status: RemoteStatus,
    /// Whether the "connected" fade-out animation has started.
    pub fade_out_started: bool,
    /// Whether the overlay should be completely hidden after fade-out.
    pub hidden: bool,
    /// A pending host-key verification prompt. While `Some`, the overlay
    /// renders a confirmation dialog instead of the usual connecting /
    /// connected view. The `oneshot::Sender` resolves the verifier future
    /// that the SSH backend is awaiting in `check_server_key`.
    pub pending_host_key: Option<PendingHostKey>,
    /// Set to `true` whenever the overlay state changes from a non-gpui
    /// thread (e.g. the SSH backend pushing a host-key prompt). The
    /// `TerminalView` frame pump polls this and folds it into its own
    /// `needs_repaint` flag — that way we get a repaint without needing
    /// an `AsyncApp` (which is not `Send`) inside the verifier closure.
    pub dirty: Arc<AtomicBool>,
}

/// A pending host-key confirmation request from the SSH backend.
pub struct PendingHostKey {
    pub info: HostKeyInfo,
    /// `Some(true)` => trust & continue, `Some(false)` => abort.
    /// `None` (dropped sender) is treated as abort.
    pub responder: Option<oneshot::Sender<bool>>,
}

impl PendingHostKey {
    /// Resolve the prompt. Returns `true` if the backend will continue.
    pub fn resolve(&mut self, accept: bool) {
        if let Some(tx) = self.responder.take() {
            let _ = tx.send(accept);
        }
    }
}

impl ConnectionOverlayState {
    pub fn new() -> Self {
        Self {
            logs: Vec::new(),
            status: RemoteStatus::Connecting,
            fade_out_started: false,
            hidden: false,
            pending_host_key: None,
            dirty: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Create an overlay that is permanently hidden — used by local
    /// terminal tabs so the connection spinner (which repaints at
    /// ~120 Hz while `status == Connecting`) never kicks in.
    ///
    /// On Windows, `PendingPtyBackend` constructs the real `PtyBackend`
    /// on a worker thread (200–500 ms for `CreatePseudoConsole` +
    /// spawning `pwsh.exe`). Driving the spinner at 120 Hz during that
    /// window stalls the whole window's render loop — the user sees a
    /// frozen UI instead of a brief blank terminal. The synchronous
    /// (pre-async) version had the same UX: brief blank terminal, then
    /// content appears. Local terminals don't need a connecting overlay
    /// at all, so we start hidden and stay hidden.
    pub fn new_hidden() -> Self {
        let mut s = Self::new();
        s.hidden = true;
        s
    }

    /// Push a log entry.
    pub fn log(&mut self, level: ConnectionLogLevel, message: impl Into<String>) {
        self.logs.push(ConnectionLogEntry {
            message: message.into(),
            level,
        });
    }

    /// Update the remote status and automatically push relevant log entries.
    pub fn update_status(&mut self, new_status: RemoteStatus, host: &str) {
        if new_status == self.status {
            return;
        }
        match new_status {
            RemoteStatus::Connecting => {
                // Reset overlay state for a new connection attempt
                self.fade_out_started = false;
                self.hidden = false;
                self.logs.clear();
                // Abort any pending host-key prompt from the previous attempt.
                if let Some(mut p) = self.pending_host_key.take() {
                    p.resolve(false);
                }
                self.log(
                    ConnectionLogLevel::Info,
                    format!("Connecting to {}...", host),
                );
            }
            RemoteStatus::Connected => {
                self.log(
                    ConnectionLogLevel::Success,
                    format!("Connected to {}", host),
                );
                // Do NOT set `fade_out_started` immediately — the watcher in
                // `TerminalView::spawn_backend_listeners` holds briefly on the
                // green "Connected" state before kicking off the fade-out so
                // the confirmation doesn't vanish before the user can read it.
            }
            RemoteStatus::Disconnected => {
                self.log(
                    ConnectionLogLevel::Error,
                    format!("Disconnected from {}", host),
                );
            }
            // Local PTY finished starting up. Trigger the fade-out so the
            // overlay (shown while `PendingPtyBackend` was constructing the
            // real backend) disappears instead of lingering on top of a
            // ready local shell. The log line is suppressed when `host`
            // is empty (the common local-terminal case) so we don't push a
            // useless "Connected to " row.
            RemoteStatus::Local => {
                if !host.is_empty() {
                    self.log(
                        ConnectionLogLevel::Success,
                        format!("Connected to {}", host),
                    );
                }
                self.fade_out_started = true;
            }
        }
        self.status = new_status;
    }

    /// Returns `true` when the overlay should be rendered.
    pub fn is_visible(&self) -> bool {
        !self.hidden || self.pending_host_key.is_some()
    }

    /// Returns `true` when the fade-out overlay (successful connection) should be rendered.
    pub fn is_fading_out(&self) -> bool {
        self.fade_out_started && !self.hidden
    }

    /// Mark the overlay as fully hidden after fade-out completes.
    pub fn mark_hidden(&mut self) {
        self.hidden = true;
    }
}

/// Shared wrapper so background tasks and the render method can both access it.
pub type SharedOverlayState = Arc<Mutex<ConnectionOverlayState>>;

/// Build the [`HostKeyVerifier`] closure that the SSH backend calls inside
/// `check_server_key`.
///
/// The closure stashes a [`PendingHostKey`] (containing a `oneshot::Sender`)
/// into the shared overlay state so the render method can show a confirm
/// dialog, then awaits the matching receiver.
///
/// # Repaint
///
/// The verifier runs on the SSH backend's tokio runtime, but the overlay is
/// rendered by the gpui foreground. We can't capture an `AsyncApp` here (it
/// is not `Send`), so instead we set the overlay's `dirty` flag — the
/// `TerminalView` frame pump polls it (alongside its own `needs_repaint`)
/// and triggers a `cx.notify()`, which makes the dialog appear promptly.
pub fn make_host_key_verifier(overlay: SharedOverlayState) -> HostKeyVerifier {
    Arc::new(move |info: HostKeyInfo| {
        let (tx, rx) = oneshot::channel::<bool>();
        let dirty;
        {
            let mut ov = overlay.lock();
            // Abort any previous (shouldn't happen) prompt and install the new one.
            if let Some(mut p) = ov.pending_host_key.take() {
                p.resolve(false);
            }
            ov.pending_host_key = Some(PendingHostKey {
                info,
                responder: Some(tx),
            });
            dirty = ov.dirty.clone();
        }
        // Signal the terminal frame pump to repaint so the dialog shows up.
        dirty.store(true, Ordering::Release);
        Box::pin(async move { rx.await.unwrap_or(false) })
    })
}

/// Build an [`AlertState`] for the host-key confirmation prompt backed by the
/// given pending prompt.
///
/// `on_confirm` / `on_cancel` receive `(&mut Window, &mut App)` (matching
/// [`crate::components::dialog::AlertState`]) and are expected to resolve the
/// pending prompt via [`PendingHostKey::resolve`] — typically the caller
/// wires them to `this.overlay.lock().pending_host_key.take()`.
pub fn host_key_alert_state(
    info: &HostKeyInfo,
    on_confirm: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_cancel: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
) -> crate::components::dialog::AlertState {
    use crate::components::dialog::{AlertSeverity, AlertState};

    let host_port = if info.port == 22 {
        info.host.clone()
    } else {
        format!("{}:{}", info.host, info.port)
    };

    AlertState {
        open: true,
        severity: AlertSeverity::Warning,
        title: t!("terminal.host_key_unknown").into(),
        description: Some(
            t!("terminal.host_key_prompt", host = host_port.as_str())
                .to_string()
                .into(),
        ),
        details: vec![
            (
                t!("terminal.host_key_algo").to_string().into(),
                info.algo.clone().into(),
            ),
            (
                t!("terminal.host_key_fingerprint").to_string().into(),
                info.fingerprint.clone().into(),
            ),
        ],
        confirm_label: t!("terminal.host_key_accept").to_string().into(),
        cancel_label: t!("terminal.host_key_cancel").to_string().into(),
        on_confirm,
        on_cancel,
    }
}

// ---- Connection Overlay Rendering ----

struct RevealAnimState {
    started_at: Instant,
    measured_height: f32,
    settled: bool,
}

/// Smooth height-unfold + spring slide-up + opacity reveal for newly appended
/// connection-overlay rows (log entries and the disconnect Reconnect button).
///
/// Unfolding height from `0 → measured_height` ensures the vertically centered
/// overlay column glides upward smoothly instead of snapping whenever a new
/// log line arrives.
#[derive(IntoElement)]
struct AnimatedRevealBlock {
    id: ElementId,
    slide_px: f32,
    child: AnyElement,
}

impl RenderOnce for AnimatedRevealBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = ElementId::NamedChild(self.id.clone().into(), "__conn_reveal".into());
        let state = window.use_keyed_state(key, cx, |_, _| RevealAnimState {
            started_at: Instant::now(),
            measured_height: 0.0,
            settled: false,
        });

        if state.read(cx).settled {
            return div().id(self.id).w_full().child(self.child).into_any_element();
        }

        let (started_at, measured_height) = {
            let s = state.read(cx);
            (s.started_at, s.measured_height)
        };
        let height_done = EASE_FLUID.is_finished(started_at, LOG_ROW_HEIGHT_ENTER);
        let spring_done = SPRING_LOG_ROW.is_finished(started_at, Duration::ZERO);

        if height_done && spring_done {
            state.update(cx, |s, _| {
                s.settled = true;
            });
            return div().id(self.id).w_full().child(self.child).into_any_element();
        }

        window.request_animation_frame();
        let height_p = if height_done {
            1.0
        } else {
            EASE_FLUID.run(started_at, LOG_ROW_HEIGHT_ENTER)
        };
        let spring_p = SPRING_LOG_ROW.run(started_at, Duration::ZERO);
        let opacity = (spring_p * 1.15 - 0.1).clamp(0.0, 1.0);
        let slide_y = (1.0 - spring_p) * self.slide_px;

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

        if height_done {
            // Height reached 100%; release `overflow_hidden` so the final
            // sub-pixel spring settle never gets clipped.
            return div()
                .id(self.id)
                .relative()
                .w_full()
                .top(px(slide_y))
                .opacity(opacity)
                .child(self.child)
                .into_any_element();
        }

        let target_h = (measured_height * height_p).max(0.0);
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
                    .opacity(opacity)
                    .child(height_probe)
                    .child(self.child),
            )
            .into_any_element()
    }
}

struct StatusPopState {
    started_at: Instant,
    settled: bool,
}

/// Subtle spring pop-in when the connection header flips between
/// `Connecting…`, `Connected`, and `Connection failed`.
#[derive(IntoElement)]
struct AnimatedStatusHeader {
    id: ElementId,
    child: AnyElement,
}

impl RenderOnce for AnimatedStatusHeader {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = ElementId::NamedChild(self.id.into(), "__conn_status_pop".into());
        let state = window.use_keyed_state(key, cx, |_, _| StatusPopState {
            started_at: Instant::now(),
            settled: false,
        });

        if state.read(cx).settled {
            return self.child;
        }

        let started_at = state.read(cx).started_at;
        if SPRING_LOG_ROW.is_finished(started_at, Duration::ZERO) {
            state.update(cx, |s, _| {
                s.settled = true;
            });
            return self.child;
        }

        window.request_animation_frame();
        let p = SPRING_LOG_ROW.run(started_at, Duration::ZERO);
        div()
            .relative()
            .top(px((1.0 - p) * 6.0))
            .opacity(p.clamp(0.0, 1.0))
            .child(self.child)
            .into_any_element()
    }
}

pub(crate) fn render_connection_overlay(
    overlay_visible: bool,
    is_fading_out: bool,
    status: RemoteStatus,
    logs: &[ConnectionLogEntry],
    count: u64,
    on_reconnect: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>>,
) -> AnyElement {
    if !overlay_visible {
        return div().into_any_element();
    }

    let status_key = match status {
        RemoteStatus::Connecting => "connecting",
        RemoteStatus::Disconnected => "disconnected",
        _ => "connected",
    };

    let accent = input_border_focused();
    let rail_state = match status {
        RemoteStatus::Connecting => RailState::Active,
        RemoteStatus::Disconnected => RailState::Error,
        _ => RailState::Success,
    };

    div()
        .id(ElementId::Name(
            format!("connection-overlay-{}", count).into(),
        ))
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .flex()
        .cursor_default()
        .items_center()
        .justify_center()
        .bg(rgb(term_bg()))
        .opacity(1.0)
        .with_transition(("connection-overlay-opacity", count))
        .transition_when_else(
            is_fading_out,
            OVERLAY_FADE_OUT,
            EASE_STANDARD,
            |el| el.opacity(0.0),
            |el| el.opacity(1.0),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_4()
                .w_full()
                .max_w(px(400.0))
                .px_6()
                .child(AnimatedStatusHeader {
                    id: ElementId::Name(format!("conn-status-{}-{}", count, status_key).into()),
                    child: div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(match status {
                            RemoteStatus::Connecting => connection_beacon_animated(
                                ElementId::Name(format!("conn-beacon-{}", count).into()),
                                18.0,
                                14.0,
                                accent,
                            ),
                            RemoteStatus::Disconnected => render_status_dot(term_red()),
                            _ => render_status_dot(term_green()),
                        })
                        .child(match status {
                            RemoteStatus::Connecting => {
                                let fg: Rgba = rgb(term_fg());
                                let bg: Rgba = rgb(term_bg());
                                let muted = Rgba {
                                    r: bg.r + (fg.r - bg.r) * 0.56,
                                    g: bg.g + (fg.g - bg.g) * 0.56,
                                    b: bg.b + (fg.b - bg.b) * 0.56,
                                    a: 1.0,
                                };
                                shimmer_text_rgba(
                                    ElementId::Name(format!("conn-title-shimmer-{}", count).into()),
                                    "Connecting…",
                                    px(14.0),
                                    muted,
                                    fg,
                                    0.20,
                                )
                            }
                            RemoteStatus::Disconnected => div()
                                .text_sm()
                                .text_color(rgb(term_fg()))
                                .child("Connection failed")
                                .into_any_element(),
                            _ => div()
                                .text_sm()
                                .text_color(rgb(term_fg()))
                                .child("Connected")
                                .into_any_element(),
                        })
                        .into_any_element(),
                })
                .child(
                    div()
                        .w_full()
                        .px_1()
                        .child(connection_shimmer_rail_animated(
                            ElementId::Name(format!("conn-rail-{}", count).into()),
                            accent,
                            rail_state,
                        )),
                )
                .child(
                    // Log list: each newly pushed entry unfolds its height
                    // (`0 -> natural_h`) with a subtle spring glide-up and
                    // fade-in so previous rows smoothly make room instead of
                    // snapping upward. Per-row vertical padding replaces a
                    // parent `gap` so Frame 0 adds 0px height.
                    div().flex().flex_col().w_full().children(
                        logs.iter().enumerate().map(|(idx, entry)| {
                            let prefix = entry.level.prefix();
                            let color = entry.level.color();
                            let text = format!("{}{}", prefix, entry.message);
                            let row_id =
                                ElementId::Name(format!("conn-log-{}-{}", count, idx).into());
                            AnimatedRevealBlock {
                                id: row_id,
                                slide_px: 10.0,
                                child: div()
                                    .w_full()
                                    .py(px(2.0))
                                    .flex()
                                    .flex_row()
                                    .items_start()
                                    .text_sm()
                                    .text_color(rgb(color))
                                    .child(text)
                                    .into_any_element(),
                            }
                        }),
                    ),
                )
                .when(status == RemoteStatus::Disconnected, |el| {
                    let mut btn =
                        Button::new(ElementId::Name(format!("reconnect-btn-{}", count).into()))
                            .h_10()
                            .centered(true)
                            .child(t!("terminal.reconnect").to_string());
                    if let Some(cb) = on_reconnect {
                        btn = btn.on_click(move |e, w, a| cb(e, w, a));
                    }
                    el.child(AnimatedRevealBlock {
                        id: ElementId::Name(format!("conn-reconnect-wrap-{}", count).into()),
                        slide_px: 10.0,
                        child: div()
                            .w_full()
                            .flex()
                            .justify_center()
                            .pt_1()
                            .child(btn)
                            .into_any_element(),
                    })
                }),
        )
        .into_any_element()
}

/// Settled status indicator dot with a soft outer halo ring for `Connected` /
/// `Connection failed`, visually echoing the active signal beacon's luminescence.
fn render_status_dot(color: u32) -> AnyElement {
    div()
        .size(px(14.0))
        .rounded_full()
        .bg(rgba((color << 8) | 0x26))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(div().size(px(7.0)).rounded_full().bg(rgb(color)))
        .into_any_element()
}
