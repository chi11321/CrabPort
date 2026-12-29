//! Shared rendering primitives for the SFTP file panels.
//!
//! Extracted from the near-identical local/remote halves of
//! [`super::panel`] and reused by the sidebar SFTP panel in
//! `views::panel::sftp`. Every function takes the per-side `id_prefix`
//! (or a fully-formed id) so the extracted markup produces exactly the
//! same element / transition IDs as the original inline copies.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::transition::Transition;
use gpui_component::VirtualListScrollHandle;
use gpui_component::input::InputState;
use rust_i18n::t;
use rustc_hash::FxHashSet;

use crate::color::*;
use crate::components::host_selector::PanelSide;
use crate::components::input::StyledInput;
use crate::components::list_row::mono_font;
use crate::components::scroll::ScrollbarOverlay;
use crate::motion::{
    EASE_FLUID, EASE_OUT, RADIUS_SM, SPRING_TACTILE, Spring, duration_fast, duration_moderate,
};

use super::view::SftpTabView;

// ---------------------------------------------------------------------------
// Side helpers
// ---------------------------------------------------------------------------

/// Per-side element-ID prefix for the SFTP tab panels.
pub(super) fn tab_id_prefix(side: PanelSide) -> &'static str {
    match side {
        PanelSide::Left => "sftp-tab-left",
        PanelSide::Right => "sftp-tab-right",
    }
}

/// The opposite panel side — used for cross-panel operations.
pub(super) fn other_side(side: PanelSide) -> PanelSide {
    match side {
        PanelSide::Left => PanelSide::Right,
        PanelSide::Right => PanelSide::Left,
    }
}

/// Click handler that opens the host-selector overlay for `side`. Shared by
/// the host chip and the disconnected panel's "Select Host" button.
pub(super) fn open_host_selector_handler(
    entity: &WeakEntity<SftpTabView>,
    side: PanelSide,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_e, w, cx| {
        let _ = entity.update(cx, |view, cx| {
            view.host_selector_open_for = Some(side);
            let hosts = view.hosts.clone();
            if let Some(ref overlay) = view.host_selector {
                overlay.update(cx, |o, cx| {
                    o.set_hosts(hosts);
                    o.open(w, cx);
                });
            }
            cx.notify();
        });
    }
}

// ---------------------------------------------------------------------------
// Remote path helpers
// ---------------------------------------------------------------------------

/// Join a remote path component onto a remote cwd string, handling the
/// trailing-slash cases. POSIX-style (forward slash).
pub(crate) fn join_remote_path(cwd: &str, name: &str) -> String {
    if cwd.ends_with('/') {
        format!("{}{}", cwd, name)
    } else {
        format!("{}/{}", cwd, name)
    }
}

/// Compute the parent path of a remote cwd string. Returns "/" for root.
pub(crate) fn remote_parent(cwd: &str) -> String {
    let mut parts: Vec<&str> = cwd.split('/').filter(|s| !s.is_empty()).collect();
    parts.pop();
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Resolve a listing row's navigation target: `.` stays on the cwd,
/// `..` goes to the parent, anything else joins onto the cwd.
pub(crate) fn remote_target_path(cwd: &str, name: &str) -> String {
    if name == "." {
        cwd.to_string()
    } else if name == ".." {
        remote_parent(cwd)
    } else {
        join_remote_path(cwd, name)
    }
}

// ---------------------------------------------------------------------------
// Listing rows (sort + ".." row + fixed row sizes)
// ---------------------------------------------------------------------------

/// Sort comparator for local listings: directories first, then
/// case-insensitive by name.
pub(crate) fn cmp_dirs_first(
    a: &crabport_sftp::FileEntry,
    b: &crabport_sftp::FileEntry,
) -> std::cmp::Ordering {
    match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// Sort comparator for remote listings: `.` and `..` first, then
/// case-insensitive by name.
pub(crate) fn cmp_remote_listing(
    a: &crabport_sftp::FileEntry,
    b: &crabport_sftp::FileEntry,
) -> std::cmp::Ordering {
    match (a.name.as_str(), b.name.as_str()) {
        (".", _) => std::cmp::Ordering::Less,
        (_, ".") => std::cmp::Ordering::Greater,
        ("..", _) => std::cmp::Ordering::Less,
        (_, "..") => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// Unified file-row height across both the terminal SFTP side panel and the
/// full-screen SFTP tab.
pub(crate) const SFTP_ROW_HEIGHT: f32 = 28.0;

/// Sort `entries` with `cmp` and precompute the uniform 28px row-size table
/// for the virtual list. The `..` parent-navigation row is rendered pinned
/// above the scrollable list via [`render_sftp_parent_row`].
pub(crate) fn build_entry_rows(
    mut entries: Vec<crabport_sftp::FileEntry>,
    cmp: fn(&crabport_sftp::FileEntry, &crabport_sftp::FileEntry) -> std::cmp::Ordering,
) -> (Rc<Vec<crabport_sftp::FileEntry>>, Rc<Vec<Size<Pixels>>>) {
    entries.sort_by(cmp);

    let item_sizes = Rc::new(
        entries
            .iter()
            .map(|_| Size {
                width: px(0.0),
                height: px(SFTP_ROW_HEIGHT),
            })
            .collect::<Vec<_>>(),
    );
    (Rc::new(entries), item_sizes)
}

/// Detect whether an SFTP or filesystem error message indicates a permission
/// failure (POSIX EACCES/EPERM, Windows Access Denied, or SFTP status code 3
/// `SSH_FX_PERMISSION_DENIED`) so the UI can surface a clear "Permission
/// denied" toast title.
pub(crate) fn is_sftp_permission_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("permissiondenied")
        || lower.contains("access is denied")
        || lower.contains("access denied")
        || lower.contains("operation not permitted")
        || lower.contains("os error 13")
        || lower.contains("os error 5")
        || lower.contains("status code 3")
        || lower.contains("code: 3")
}

/// Minimum cooldown between consecutive parent-directory double-click triggers
/// so frantic clicking never leaps multiple levels at once.
const PARENT_NAV_COOLDOWN: Duration = Duration::from_millis(260);
/// Extra guard window while waiting for an async remote directory change for
/// the same `cwd` to complete.
const PARENT_NAV_SAME_CWD_GUARD: Duration = Duration::from_millis(600);

#[derive(Default)]
struct ParentRowTriggerState {
    last_cwd: Option<String>,
    last_triggered_at: Option<Instant>,
}

#[derive(IntoElement)]
struct SftpParentRow {
    id: ElementId,
    cwd: String,
    can_go_up: bool,
    on_navigate_up: Rc<dyn Fn(&mut Window, &mut App) + 'static>,
}

impl RenderOnce for SftpParentRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let guard_key = ElementId::NamedChild(self.id.clone().into(), "__parent_nav_guard".into());
        let guard_state =
            window.use_keyed_state(guard_key, cx, |_, _| ParentRowTriggerState::default());

        let row_id = self.id;
        let can_go_up = self.can_go_up;
        let cwd = self.cwd;
        let on_navigate_up = self.on_navigate_up;
        let rest_bg = rgba((surface_hover() << 8) | 0x00);
        let hover_bg = rgb(surface_hover());

        div()
            .id(row_id.clone())
            .w_full()
            .h(px(SFTP_ROW_HEIGHT))
            .flex_shrink_0()
            .px(px(14.0))
            .border_b_1()
            .border_color(rgba((border() << 8) | 0x99))
            .bg(rest_bg)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .when(can_go_up, |el| {
                el.cursor_pointer()
                    .on_mouse_down(MouseButton::Left, move |event, w, cx| {
                        // Only fire on a true OS double-click (`click_count == 2`),
                        // never on spaced single clicks (`click_count == 1`) or
                        // triple/quadruple clicks (`click_count >= 3`).
                        if event.click_count != 2 {
                            return;
                        }
                        let should_fire = guard_state.update(cx, |s, _| {
                            let now = Instant::now();
                            if let Some(prev_at) = s.last_triggered_at {
                                let elapsed = now.saturating_duration_since(prev_at);
                                if elapsed < PARENT_NAV_COOLDOWN {
                                    return false;
                                }
                                if s.last_cwd.as_deref() == Some(cwd.as_str())
                                    && elapsed < PARENT_NAV_SAME_CWD_GUARD
                                {
                                    return false;
                                }
                            }
                            s.last_cwd = Some(cwd.clone());
                            s.last_triggered_at = Some(now);
                            true
                        });
                        if should_fire {
                            (on_navigate_up)(w, cx);
                        }
                    })
            })
            .when(!can_go_up, |el| el.opacity(0.4))
            .with_transition(row_id)
            .transition_on_hover(duration_fast(), EASE_OUT, move |hovered, el| {
                if can_go_up && *hovered {
                    el.bg(hover_bg)
                } else {
                    el.bg(rest_bg)
                }
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        svg()
                            .path("icons/arrow-left.svg")
                            .size(px(14.0))
                            .flex_shrink_0()
                            .text_color(rgb(if can_go_up {
                                term_blue()
                            } else {
                                text_muted()
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(mono_font())
                            .text_color(rgb(if can_go_up {
                                text_primary()
                            } else {
                                text_muted()
                            }))
                            .child(".."),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(text_muted()))
                    .opacity(0.65)
                    .child(t!("sftp.parent_dir").to_string()),
            )
    }
}

/// Pinned parent-directory (`..`) navigation row rendered fixed at the top of
/// the SFTP file list. Triggers strictly on double-click (`click_count == 2`)
/// with cooldown + same-cwd in-flight dedup so rapid multi-clicking never
/// fires duplicate parent jumps.
pub(crate) fn render_sftp_parent_row(
    id: impl Into<ElementId>,
    cwd: impl Into<String>,
    can_go_up: bool,
    on_navigate_up: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    SftpParentRow {
        id: id.into(),
        cwd: cwd.into(),
        can_go_up,
        on_navigate_up: Rc::new(on_navigate_up),
    }
}

// ---------------------------------------------------------------------------
// Column formatting helpers
// ---------------------------------------------------------------------------

/// Format a byte count as a human-readable string (e.g. "1.2 KB", "3.4 MB").
/// Returns an empty string for `None` (directories or unavailable).
fn format_size(opt: Option<u64>) -> String {
    match opt {
        None => String::new(),
        Some(bytes) => {
            const KB: f64 = 1024.0;
            const MB: f64 = 1024.0 * 1024.0;
            const GB: f64 = 1024.0 * 1024.0 * 1024.0;
            let b = bytes as f64;
            if b >= GB {
                format!("{:.1} GB", b / GB)
            } else if b >= MB {
                format!("{:.1} MB", b / MB)
            } else if b >= KB {
                format!("{:.1} KB", b / KB)
            } else {
                format!("{} B", bytes)
            }
        }
    }
}

/// Format a Unix timestamp (seconds) as "YYYY-MM-DD HH:MM".
/// Returns an empty string for `None`.
fn format_modified(opt: Option<i64>) -> String {
    match opt {
        None => String::new(),
        Some(secs) => {
            // Civil-time conversion from Unix epoch seconds, no external crate.
            // Algorithm: Howard Hinnant's "days_from_civil" in reverse.
            let days = secs.div_euclid(86400);
            let secs_of_day = secs.rem_euclid(86400) as u32;
            let hour = secs_of_day / 3600;
            let minute = (secs_of_day % 3600) / 60;

            // Convert days since epoch to (y, m, d).
            let z = days + 719468; // epoch 1970-01-01 → civil 0000-03-01
            let era = if z >= 0 { z } else { z - 146096 } / 146097;
            let doe = z - era * 146097; // [0, 146097)
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
            let y = yoe + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
            let mp = (5 * doy + 2) / 153; // [0, 11]
            let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
            let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
            let year = if m <= 2 { y + 1 } else { y };

            format!("{:04}-{:02}-{:02} {:02}:{:02}", year, m, d, hour, minute)
        }
    }
}

/// Render the 3 metadata columns (size, permissions, modified) for a file row,
/// using the same monospace muted treatment as the right-hand SFTP panel.
fn render_metadata_columns(
    size: Option<u64>,
    permissions: &Option<String>,
    modified: Option<i64>,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .font_family(mono_font())
        .text_xs()
        .text_color(rgb(text_muted()))
        .opacity(0.75)
        .child(
            div()
                .w(px(76.0))
                .text_right()
                .whitespace_nowrap()
                .overflow_hidden()
                .child(format_size(size)),
        )
        .child(
            div()
                .w(px(86.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(permissions.clone().unwrap_or_default()),
        )
        .child(
            div()
                .w(px(116.0))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(format_modified(modified)),
        )
}

// ---------------------------------------------------------------------------
// Host selector opening (chip / disconnected button)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Drag-over tracking
// ---------------------------------------------------------------------------

/// `on_drag_move` listener that keeps a panel's `drag_over` flag in sync
/// with whether the cursor is inside the list bounds. Generic over the
/// drag payload type `T`.
pub(super) fn panel_drag_over_tracker<T: 'static>(
    entity: &WeakEntity<SftpTabView>,
    side: PanelSide,
) -> impl Fn(&DragMoveEvent<T>, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |e, _w, cx| {
        let _ = entity.update(cx, |view, cx| {
            let panel = view.panel_mut(side);
            let should = e.bounds.contains(&e.event.position);
            if panel.drag_over != should {
                panel.drag_over = should;
                cx.notify();
            }
        });
    }
}

/// Zero-size canvas that registers a window-level `FileDropEvent`
/// listener during paint. When the OS reports the drag has left the
/// window entirely (`Exited`), `on_exit` runs so the drop-zone overlay
/// doesn't get stuck visible — `on_drag_move` can't catch this because
/// `Exited` is not a `MouseMoveEvent`.
pub(crate) fn render_drag_exit_canvas(on_exit: impl Fn(&mut App) + 'static) -> impl IntoElement {
    let on_exit = Rc::new(on_exit);
    canvas(
        |_bounds, _window, _cx| {},
        move |_bounds, _state, window, _cx| {
            window.on_mouse_event({
                let on_exit = on_exit.clone();
                move |event: &FileDropEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if matches!(event, FileDropEvent::Exited) {
                        on_exit(cx);
                    }
                }
            });
        },
    )
    .w_0()
    .h_0()
}

// ---------------------------------------------------------------------------
// Directory navigation feedback (directional slide + path flash)
// ---------------------------------------------------------------------------

/// Crisp critically-damped-leaning spring for SFTP directory list glides.
const SPRING_SFTP_NAV: Spring = Spring::new(400.0, 32.0);
/// Duration of the luminous arrival sweep bar along the top of the file list.
const NAV_SWEEP_DURATION: Duration = Duration::from_millis(280);
/// Duration of the path input border/wash highlight pulse on directory change.
const PATH_FLASH_DURATION: Duration = Duration::from_millis(360);

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavDirection {
    /// Navigated deeper into a child folder (slide in from right).
    Deeper,
    /// Navigated up to a parent folder (slide in from left).
    Up,
    /// Jumped across unrelated paths (subtle upward glide).
    Jump,
}

fn classify_nav_direction(prev: &str, next: &str) -> NavDirection {
    let p = prev.trim_end_matches(['/', '\\']);
    let n = next.trim_end_matches(['/', '\\']);
    if n.len() > p.len()
        && (p.is_empty()
            || (n.starts_with(p) && matches!(n.as_bytes().get(p.len()), Some(b'/' | b'\\'))))
    {
        NavDirection::Deeper
    } else if p.len() > n.len()
        && (n.is_empty()
            || (p.starts_with(n) && matches!(p.as_bytes().get(n.len()), Some(b'/' | b'\\'))))
    {
        NavDirection::Up
    } else {
        NavDirection::Jump
    }
}

struct DirTransitionState {
    last_cwd: String,
    started_at: Instant,
    direction: NavDirection,
    active: bool,
}

/// Wraps an SFTP virtual file list and plays a directional glide + fade-in
/// alongside a subtle top `2px` accent sweep whenever `cwd` changes, giving
/// clear spatial feedback for entering subfolders vs. stepping up to parent.
#[derive(IntoElement)]
pub(crate) struct SftpDirTransition {
    id: ElementId,
    cwd: String,
    child: AnyElement,
}

impl SftpDirTransition {
    pub(crate) fn new(
        id: impl Into<ElementId>,
        cwd: impl Into<String>,
        child: AnyElement,
    ) -> Self {
        Self {
            id: id.into(),
            cwd: cwd.into(),
            child,
        }
    }
}

impl RenderOnce for SftpDirTransition {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = ElementId::NamedChild(self.id.clone().into(), "__sftp_dir_nav".into());
        let initial_cwd = self.cwd.clone();
        let state = window.use_keyed_state(key, cx, |_, _| DirTransitionState {
            last_cwd: initial_cwd,
            started_at: Instant::now(),
            direction: NavDirection::Jump,
            active: false,
        });

        // Fast read-only path when idle and cwd has not changed.
        {
            let read = state.read(cx);
            if !read.active && read.last_cwd == self.cwd {
                return div().size_full().child(self.child).into_any_element();
            }
        }

        let (active, started_at, direction) = state.update(cx, |s, _| {
            if s.last_cwd != self.cwd {
                s.direction = classify_nav_direction(&s.last_cwd, &self.cwd);
                s.last_cwd = self.cwd;
                s.started_at = Instant::now();
                s.active = true;
            }
            let nav_done = SPRING_SFTP_NAV.is_finished(s.started_at, Duration::ZERO);
            let sweep_done = EASE_FLUID.is_finished(s.started_at, NAV_SWEEP_DURATION);
            if nav_done && sweep_done {
                s.active = false;
            }
            (s.active, s.started_at, s.direction)
        });

        if !active {
            return div().size_full().child(self.child).into_any_element();
        }

        window.request_animation_frame();
        let nav_p = SPRING_SFTP_NAV.run(started_at, Duration::ZERO);
        let sweep_p = EASE_FLUID.run(started_at, NAV_SWEEP_DURATION);
        let opacity = (0.28 + 0.72 * nav_p).clamp(0.0, 1.0);
        let (dx, dy) = match direction {
            NavDirection::Deeper => ((1.0 - nav_p) * 14.0, 0.0),
            NavDirection::Up => ((1.0 - nav_p) * -14.0, 0.0),
            NavDirection::Jump => (0.0, (1.0 - nav_p) * 8.0),
        };
        let sweep_alpha = ((1.0 - sweep_p) * 0.85).clamp(0.0, 1.0);
        let accent: Hsla = rgb(term_blue()).into();

        div()
            .size_full()
            .relative()
            .child(
                div()
                    .size_full()
                    .relative()
                    .left(px(dx))
                    .top(px(dy))
                    .opacity(opacity)
                    .child(self.child),
            )
            .when(sweep_alpha > 0.01, |el| {
                el.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .h(px(2.0))
                        .w(DefiniteLength::Fraction(sweep_p.clamp(0.05, 1.0)))
                        .rounded_full()
                        .bg(Hsla {
                            a: sweep_alpha,
                            ..accent
                        }),
                )
            })
            .into_any_element()
    }
}

struct PathFlashState {
    last_cwd: String,
    started_at: Instant,
    active: bool,
}

/// Wraps an SFTP path input container and flashes a subtle `term_blue()` halo
/// whenever `cwd` changes, pairing with [`SftpDirTransition`] so directory
/// arrival registers immediately in both the toolbar and the file list.
#[derive(IntoElement)]
pub(crate) struct SftpPathHighlight {
    id: ElementId,
    cwd: String,
    child: AnyElement,
}

impl SftpPathHighlight {
    pub(crate) fn new(
        id: impl Into<ElementId>,
        cwd: impl Into<String>,
        child: AnyElement,
    ) -> Self {
        Self {
            id: id.into(),
            cwd: cwd.into(),
            child,
        }
    }
}

impl RenderOnce for SftpPathHighlight {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let key = ElementId::NamedChild(self.id.into(), "__sftp_path_flash".into());
        let initial_cwd = self.cwd.clone();
        let state = window.use_keyed_state(key, cx, |_, _| PathFlashState {
            last_cwd: initial_cwd,
            started_at: Instant::now(),
            active: false,
        });

        {
            let read = state.read(cx);
            if !read.active && read.last_cwd == self.cwd {
                return div()
                    .flex_1()
                    .min_w_0()
                    .child(self.child)
                    .into_any_element();
            }
        }

        let (active, started_at) = state.update(cx, |s, _| {
            if s.last_cwd != self.cwd {
                s.last_cwd = self.cwd;
                s.started_at = Instant::now();
                s.active = true;
            }
            if EASE_FLUID.is_finished(s.started_at, PATH_FLASH_DURATION) {
                s.active = false;
            }
            (s.active, s.started_at)
        });

        if !active {
            return div()
                .flex_1()
                .min_w_0()
                .child(self.child)
                .into_any_element();
        }

        window.request_animation_frame();
        let p = EASE_FLUID.run(started_at, PATH_FLASH_DURATION);
        let intensity = (1.0 - p).clamp(0.0, 1.0);
        let accent: Hsla = rgb(term_blue()).into();

        div()
            .flex_1()
            .min_w_0()
            .relative()
            .rounded(RADIUS_SM)
            .child(self.child)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(RADIUS_SM)
                    .bg(Hsla {
                        a: 0.14 * intensity,
                        ..accent
                    })
                    .border_1()
                    .border_color(Hsla {
                        a: 0.65 * intensity,
                        ..accent
                    }),
            )
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Row visuals
// ---------------------------------------------------------------------------

#[derive(IntoElement)]
struct AnimatedSelectionBar {
    id: ElementId,
    selected: bool,
}

impl RenderOnce for AnimatedSelectionBar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sample = Presence::new(self.id, self.selected, duration_moderate(), SPRING_TACTILE)
            .sample(window, cx);
        if !sample.is_mounted() {
            // Keep `.absolute().size_0()` even when unmounted so the element
            // stays out of the parent row's `flex_row().gap_2()` flow and never
            // shifts the row's icon/label horizontally on select or deselect.
            return div().absolute().size_0().into_any_element();
        }
        let p = sample.progress;
        // Expand vertically from the center (`10px -> 3px` top/bottom inset)
        // so selecting a file pops the blue accent pill crisply into place.
        let inset = 10.0 - 7.0 * p;
        div()
            .absolute()
            .top(px(inset))
            .bottom(px(inset))
            .left(px(1.0))
            .w(px(3.0))
            .rounded_full()
            .bg(rgb(term_blue()))
            .opacity(p)
            .into_any_element()
    }
}

/// Animated blue accent pill on the left edge of a selected row. Expands
/// smoothly from the vertical center on select and retracts cleanly on
/// deselect without allocating an `AnimatedWrapper`.
pub(crate) fn render_selection_bar(bar_id: String, is_selected: bool) -> impl IntoElement {
    AnimatedSelectionBar {
        id: ElementId::Name(SharedString::from(bar_id)),
        selected: is_selected,
    }
}

/// Attach the shared visual tail to an SFTP tab file row, matching the
/// right-hand SFTP panel's exact visual treatment: crisp blue tinted selection
/// surface + hairline accent border + spring-expanded left pill, `term_blue()`
/// folder icons, `arrow-left` parent icon, dimmed dotfiles, monospace metadata
/// columns, and subtle folder chevrons.
#[allow(clippy::too_many_arguments)]
pub(super) fn file_row_visuals(
    row: Stateful<Div>,
    transition_id: ElementId,
    id_prefix: &str,
    i: usize,
    name: String,
    is_dir: bool,
    entity: WeakEntity<SftpTabView>,
    side: PanelSide,
    is_highlighted: bool,
    is_selected: bool,
    is_renaming: bool,
    rename_input: Option<Entity<InputState>>,
    entry_size: Option<u64>,
    entry_permissions: Option<String>,
    entry_modified: Option<i64>,
) -> impl IntoElement {
    let is_parent = name == "..";
    let is_hidden = name.starts_with('.') && !is_parent;
    let icon_path = if is_parent {
        "icons/arrow-left.svg"
    } else if is_dir {
        "icons/folder.svg"
    } else {
        "icons/file.svg"
    };
    let icon_color = if is_selected || (is_dir && !is_parent) {
        term_blue()
    } else {
        text_muted()
    };

    row.border_1()
        .border_color(rgba(0x00000000))
        .with_transition(transition_id)
        .on_hover({
            let name = name.clone();
            move |hovered, _w, cx| {
                let _ = entity.update(cx, |view, cx| {
                    let panel = view.panel_mut(side);
                    if *hovered {
                        panel.hovered = Some(name.clone());
                    } else if panel.hovered.as_deref() == Some(name.as_str()) {
                        panel.hovered = None;
                    }
                    cx.notify();
                });
            }
        })
        .transition_when_else(
            is_highlighted || is_selected,
            duration_fast(),
            EASE_OUT,
            move |el| {
                if is_selected && is_highlighted {
                    el.bg(rgba((term_blue() << 8) | 0x42))
                        .border_color(rgba((term_blue() << 8) | 0x6E))
                } else if is_selected {
                    el.bg(rgba((term_blue() << 8) | 0x30))
                        .border_color(rgba((term_blue() << 8) | 0x52))
                } else {
                    el.bg(rgb(surface_hover()))
                        .border_color(rgba(0x00000000))
                }
            },
            |el| {
                el.bg(rgba((surface_hover() << 8) | 0x00))
                    .border_color(rgba(0x00000000))
            },
        )
        .relative()
        .child(render_selection_bar(
            format!("{id_prefix}-bar-{i}"),
            is_selected,
        ))
        .child(
            svg()
                .path(icon_path)
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(rgb(icon_color))
                .when(is_hidden && !is_selected, |el| el.opacity(0.6)),
        )
        .when_some(
            if is_renaming { rename_input } else { None },
            |el, input| {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(StyledInput::new(format!("{id_prefix}-rename-{i}"), input).xsmall()),
                )
                .child(render_metadata_columns(
                    entry_size,
                    &entry_permissions,
                    entry_modified,
                ))
            },
        )
        .when(!is_renaming, |el| {
            el.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .text_xs()
                            .when(is_selected, |el| el.font_weight(FontWeight::MEDIUM))
                            .text_color(rgb(if is_selected {
                                text_primary()
                            } else if is_parent || is_hidden {
                                text_muted()
                            } else {
                                text_primary()
                            }))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(name.clone()),
                    )
                    .when(is_dir && !is_parent, |el| {
                        el.child(
                            svg()
                                .path("icons/chevron-right.svg")
                                .size(px(11.0))
                                .flex_shrink_0()
                                .text_color(rgb(if is_selected {
                                    term_blue()
                                } else {
                                    text_muted()
                                }))
                                .opacity(if is_selected || is_highlighted {
                                    0.9
                                } else {
                                    0.35
                                }),
                        )
                    }),
            )
            .child(render_metadata_columns(
                entry_size,
                &entry_permissions,
                entry_modified,
            ))
        })
}

#[derive(IntoElement)]
struct SftpStatusFooter {
    id: ElementId,
    entry_count: usize,
    selected_count: usize,
}

impl RenderOnce for SftpStatusFooter {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let sel_presence = Presence::new(
            ElementId::NamedChild(self.id.into(), "__sel_text".into()),
            self.selected_count > 0,
            duration_moderate(),
            SPRING_TACTILE,
        )
        .sample(window, cx);

        let display_count = self.selected_count.max(1);

        div()
            .h(px(24.0))
            .flex_shrink_0()
            .px_2p5()
            .border_t_1()
            .border_color(rgb(border()))
            .bg(rgb(bg_tab_bar()))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .font_family(mono_font())
            .text_xs()
            .text_color(rgb(text_muted()))
            .child(t!("sftp.footer_items", count = self.entry_count).to_string())
            .when(sel_presence.is_mounted(), |el| {
                let p = sel_presence.progress;
                el.child(
                    div()
                        .relative()
                        .left(px((1.0 - p) * 6.0))
                        .opacity(p)
                        .text_color(rgb(term_blue()))
                        .child(t!("sftp.footer_selected", count = display_count).to_string()),
                )
            })
    }
}

/// Compact Ghostty-style 24px status footer shared between the right-hand SFTP
/// panel and both panes of the full-screen SFTP tab.
pub(crate) fn render_sftp_status_footer(
    id: impl Into<ElementId>,
    entry_count: usize,
    selected_count: usize,
) -> impl IntoElement {
    SftpStatusFooter {
        id: id.into(),
        entry_count,
        selected_count,
    }
}

/// Shared inline "new folder" input row used above the file list in both the
/// right-hand SFTP panel and the full-screen SFTP tab.
pub(crate) fn render_sftp_mkdir_row(id: SharedString, input: Entity<InputState>) -> impl IntoElement {
    div()
        .id(SharedString::from(format!("{id}-row")))
        .w_full()
        .h(px(SFTP_ROW_HEIGHT))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px(px(14.0))
        .bg(rgba((surface_hover() << 8) | 0x55))
        .border_b_1()
        .border_color(rgb(border()))
        .child(
            svg()
                .path("icons/folder.svg")
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(rgb(term_blue())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .rounded(RADIUS_SM)
                .child(StyledInput::new(id, input).xsmall()),
        )
}

// ---------------------------------------------------------------------------
// Scroll + action button chrome
// ---------------------------------------------------------------------------

/// Scrollbar overlay: absolutely positioned on the list's right edge,
/// transparent track, thumb only on hover, with smooth mouse-wheel scrolling.
pub(crate) fn render_scrollbar_overlay(
    id: impl Into<ElementId>,
    scroll_handle: &VirtualListScrollHandle,
) -> impl IntoElement {
    ScrollbarOverlay::vertical(id, scroll_handle.clone())
}

// ---------------------------------------------------------------------------
// Selection helpers (plain click, Ctrl/Cmd toggle, Shift range select)
// ---------------------------------------------------------------------------

/// Update `selected` and `anchor` for a left-click on `clicked_name` against
/// the currently **rendered** row order (`rendered_entries`).
///
/// - `Shift + click`: selects every selectable (`!= "." && != ".."`) rendered
///   entry between `anchor` and `clicked_name` (inclusive), keeping `anchor`
///   fixed so subsequent Shift-clicks expand or shrink from the same pivot.
///   Replaces the prior selection unless `secondary` (Ctrl/Cmd) is also held.
/// - `Ctrl/Cmd + click`: toggles `clicked_name` and moves `anchor` to it.
/// - Plain click: selects only `clicked_name` and sets `anchor` to it.
pub(crate) fn apply_selection_click(
    selected: &mut FxHashSet<String>,
    anchor: &mut Option<String>,
    rendered_entries: &[crabport_sftp::FileEntry],
    clicked_name: &str,
    shift: bool,
    secondary: bool,
) {
    if clicked_name == "." || clicked_name == ".." {
        return;
    }

    if shift {
        let anchor_idx = anchor
            .as_deref()
            .and_then(|a| rendered_entries.iter().position(|e| e.name == a));
        let target_idx = rendered_entries.iter().position(|e| e.name == clicked_name);
        if let (Some(a), Some(t)) = (anchor_idx, target_idx) {
            if !secondary {
                selected.clear();
            }
            let (lo, hi) = if a <= t { (a, t) } else { (t, a) };
            for entry in &rendered_entries[lo..=hi] {
                if entry.name != "." && entry.name != ".." {
                    selected.insert(entry.name.clone());
                }
            }
            return;
        }
    }

    if secondary {
        if selected.contains(clicked_name) {
            selected.remove(clicked_name);
        } else {
            selected.insert(clicked_name.to_string());
        }
        *anchor = Some(clicked_name.to_string());
    } else {
        selected.clear();
        selected.insert(clicked_name.to_string());
        *anchor = Some(clicked_name.to_string());
    }
}

#[cfg(test)]
mod tests {
    use rustc_hash::FxHashSet;

    use super::apply_selection_click;

    fn entry(name: &str, is_dir: bool) -> crabport_sftp::FileEntry {
        crabport_sftp::FileEntry {
            name: name.to_string(),
            is_dir,
            size: None,
            permissions: None,
            modified: None,
        }
    }

    #[test]
    fn shift_click_selects_rendered_range_forward_and_backward() {
        let rows = vec![
            entry("..", true),
            entry("alpha", true),
            entry("beta", false),
            entry("gamma", false),
            entry("delta", false),
            entry("epsilon", false),
        ];
        let mut selected = FxHashSet::default();
        let mut anchor = None;

        // First click establishes anchor at "beta".
        apply_selection_click(&mut selected, &mut anchor, &rows, "beta", false, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 1);
        assert!(selected.contains("beta"));

        // Shift+click forward to "delta" selects beta, gamma, delta (anchor stays "beta").
        apply_selection_click(&mut selected, &mut anchor, &rows, "delta", true, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 3);
        assert!(selected.contains("beta"));
        assert!(selected.contains("gamma"));
        assert!(selected.contains("delta"));

        // Shift+click backward to "alpha" pivots around "beta" → alpha, beta.
        apply_selection_click(&mut selected, &mut anchor, &rows, "alpha", true, false);
        assert_eq!(anchor.as_deref(), Some("beta"));
        assert_eq!(selected.len(), 2);
        assert!(selected.contains("alpha"));
        assert!(selected.contains("beta"));
        assert!(!selected.contains(".."));

        // Ctrl+Shift+click adds another range without clearing existing selection.
        apply_selection_click(&mut selected, &mut anchor, &rows, "epsilon", true, true);
        assert_eq!(selected.len(), 5);
        assert!(selected.contains("alpha"));
        assert!(selected.contains("epsilon"));
    }

    #[test]
    fn shift_click_without_anchor_falls_back_to_single_select() {
        let rows = vec![entry("..", true), entry("a.txt", false), entry("b.txt", false)];
        let mut selected = FxHashSet::default();
        let mut anchor = None;

        apply_selection_click(&mut selected, &mut anchor, &rows, "b.txt", true, false);
        assert_eq!(anchor.as_deref(), Some("b.txt"));
        assert_eq!(selected.len(), 1);
        assert!(selected.contains("b.txt"));
    }
}
