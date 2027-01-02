//! SFTP transfer panel — live jobs (with pause / cancel) plus recent
//! history.
//!
//! Like the global tooltip / context-menu controllers, this is an `Entity`
//! held by the app root and rendered as a top-level overlay (not inside the
//! `SftpTabView` view tree). It opens from either of the SFTP tab's toolbar
//! affordances:
//!
//! - the **transfer-history** button, and
//! - the **in-flight progress chip** (clicking it expands the same panel).
//!
//! ## Jobs vs. records
//!
//! A [`TransferJob`] is one transfer the user started from a UI surface that
//! went through this controller. The job owns the transfer's
//! [`TransferControl`], so the panel can
//!
//! - render live byte progress (the backend mirrors `done` / `total` and the
//!   current stage into the control on every chunk), and
//! - pause / resume / cancel it from the row's buttons.
//!
//! When the backend reports the transfer finished it calls
//! [`TransferControl::finish`]. The next render retires the job into
//! [`TransferRecord`] history (see [`TransferCenter::retire_finished`]) —
//! that is what keeps the panel honest even if it missed the broadcast
//! event. Non-transfer operations (rename / delete / mkdir / edit) push
//! records directly via [`TransferCenter::push`].

use std::rc::Rc;
use std::sync::Arc;

use crabport_core::t;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::preset::popover::{
    Popover, PopoverAlign, PopoverConfig, PopoverExt, PopoverSample,
};
use gpui_component::{VirtualListScrollHandle, v_virtual_list};

use crate::color::*;
use crate::components::button::Button;
use crate::components::list_row::mono_font;
use crate::components::scroll::ScrollbarOverlay;
use crate::components::tooltip::TooltipController;
use crate::icons::{color_icon, file_type_icon};
use crate::layouts::toolbar::color_accent;
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_LG, RADIUS_MD, RADIUS_SM, duration_fast, duration_popover,
};
use crabport_sftp::TransferControl;
use crabport_terminal::terminal::SftpTransferKind;

/// Maximum history records kept in memory. Older entries are dropped (FIFO).
const MAX_RECORDS: usize = 200;
/// Hard cap on simultaneous job rows — a runaway caller can't grow the panel
/// without bound. Transfers past the cap still run; they just aren't listed.
const MAX_JOBS: usize = 32;

/// Panel width in px. Roomy enough for file-type badges, progress track,
/// byte counters, and trailing pause/cancel controls without crowding.
const PANEL_W: f32 = 440.0;
/// Panel height in px. Fixed so the popover doesn't jump as jobs start and
/// finish; the list inside scrolls instead.
const PANEL_H: f32 = 400.0;

/// Row heights for the virtualized list (`v_virtual_list` requires upfront
/// per-item sizes).
const SECTION_ROW_HEIGHT: f32 = 28.0;
const JOB_ROW_HEIGHT: f32 = 68.0;
const RECORD_ROW_HEIGHT: f32 = 46.0;

/// One row of the merged transfer list: section header, in-flight job card,
/// or completed history entry. All share one virtualized scroll area.
#[derive(Clone)]
enum TransferRow {
    Section {
        label: SharedString,
        count: Option<usize>,
        accent: Option<u32>,
    },
    Job(TransferJob),
    Record(TransferRecord),
}

/// A completed SFTP transfer, captured for the history section.
///
/// Records are kept in-memory only (one `Vec` per controller), most-
/// recent-first. We don't persist them to the Store — the history is meant
/// as a "what just happened" aid within a session, not a permanent log.
#[derive(Clone, Debug)]
pub struct TransferRecord {
    pub kind: SftpTransferKind,
    pub success: bool,
    /// The backend-supplied detail string — typically the path of the file
    /// that was processed. Kept verbatim so the user sees exactly what the
    /// backend reported.
    pub message: String,
    /// When the transfer finished (local Unix timestamp), for display.
    pub finished_at: i64,
}

/// One in-flight transfer the user can pause / cancel.
#[derive(Clone)]
pub struct TransferJob {
    /// Monotonic id, unique within this controller.
    pub id: u64,
    pub kind: SftpTransferKind,
    /// Short, human-readable subject: the file name (or "N files" for a
    /// batch), not the full path — the panel is narrow.
    pub label: String,
    /// The transfer's control handle. Shared with the backend task.
    pub control: Arc<TransferControl>,
    /// When the job started (local Unix timestamp), for display.
    pub started_at: i64,
}

/// Global SFTP transfer panel state.
pub struct TransferCenter {
    /// Most-recent-first. Capped at [`MAX_RECORDS`].
    records: Vec<TransferRecord>,
    /// In-flight jobs, most-recent-first.
    jobs: Vec<TransferJob>,
    /// Scroll position for the virtualized list. Persisted across renders so
    /// reopening the panel lands where the user left off.
    scroll_handle: VirtualListScrollHandle,
    /// Shared app-wide tooltip controller for popover header icon tooltips.
    tooltip: Entity<TooltipController>,
    /// Where to anchor the panel (button's window-relative position).
    anchor: Option<Point<Pixels>>,
    open: bool,
    /// Id source for [`TransferJob`]s.
    next_id: u64,
}

impl TransferCenter {
    pub fn new(tooltip: Entity<TooltipController>) -> Self {
        Self {
            records: Vec::new(),
            jobs: Vec::new(),
            scroll_handle: VirtualListScrollHandle::new(),
            tooltip,
            anchor: None,
            open: false,
            next_id: 1,
        }
    }

    /// Append a history record (for operations that don't run as jobs —
    /// rename / delete / mkdir / edit, or transfers started outside the UI
    /// surfaces that create jobs).
    pub fn push(&mut self, record: TransferRecord, cx: &mut Context<Self>) {
        self.records.insert(0, record);
        if self.records.len() > MAX_RECORDS {
            self.records.truncate(MAX_RECORDS);
        }
        cx.notify();
    }

    /// Clear all completed history records (in-flight jobs remain untouched).
    pub fn clear_history(&mut self, cx: &mut Context<Self>) {
        if self.records.is_empty() {
            return;
        }
        self.records.clear();
        cx.notify();
    }

    /// Pause all active transfers if any is still running; otherwise resume
    /// all paused transfers. Cancelled jobs are ignored.
    pub fn toggle_pause_all(&mut self, cx: &mut Context<Self>) {
        let should_pause = self
            .jobs
            .iter()
            .any(|j| !j.control.is_cancelled() && !j.control.is_paused());
        let mut changed = false;
        for job in &self.jobs {
            if job.control.is_cancelled() {
                continue;
            }
            if should_pause {
                job.control.pause();
            } else {
                job.control.resume();
            }
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Cancel every in-flight transfer that isn't already cancelling.
    pub fn cancel_all(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        for job in &self.jobs {
            if !job.control.is_cancelled() {
                job.control.cancel();
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// Register a job and hand back its id. Called *before* the backend
    /// transfer starts so the panel never shows a job that already completed.
    pub fn start_job(
        &mut self,
        kind: SftpTransferKind,
        label: impl Into<String>,
        control: Arc<TransferControl>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        if self.jobs.len() < MAX_JOBS {
            self.jobs.insert(
                0,
                TransferJob {
                    id,
                    kind,
                    label: label.into(),
                    control,
                    started_at: now_secs(),
                },
            );
        }
        cx.notify();
        id
    }

    /// Reap jobs whose transfer has finished and file them as history.
    ///
    /// Safe to call every render: the work is proportional to the number of
    /// active jobs (a handful) and no-ops when nothing finished. We
    /// deliberately do **not** notify from here — the caller is already
    /// inside a render.
    fn retire_finished(&mut self) {
        let mut kept: Vec<TransferJob> = Vec::with_capacity(self.jobs.len());
        for job in self.jobs.drain(..) {
            if !job.control.is_finished() {
                kept.push(job);
                continue;
            }
            // Keep the file name visible for cancelled jobs too so the user
            // can tell which transfer was aborted.
            let message = if job.control.is_cancelled() {
                format!("{} · {}", job.label, t!("sftp.transfer_cancelled"))
            } else if job.control.success() {
                job.label.clone()
            } else {
                let err = job.control.message();
                if err.is_empty() {
                    job.label.clone()
                } else {
                    err
                }
            };
            self.records.insert(
                0,
                TransferRecord {
                    kind: job.kind,
                    success: job.control.success(),
                    message,
                    finished_at: now_secs(),
                },
            );
        }
        self.jobs = kept;
        if self.records.len() > MAX_RECORDS {
            self.records.truncate(MAX_RECORDS);
        }
    }

    /// Toggle the panel open/closed at `anchor` (window-relative).
    pub fn toggle(&mut self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        if self.open {
            self.hide(cx);
        } else {
            self.show(anchor, cx);
        }
    }

    /// Show the panel at `anchor`, replacing any currently-showing one.
    pub fn show(&mut self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        self.anchor = Some(anchor);
        self.open = true;
        cx.notify();
    }

    /// Begin the fade-out dismiss animation.
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if !self.open {
            return;
        }
        self.open = false;
        self.tooltip.update(cx, |t, cx| t.dismiss(cx));
        cx.notify();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Dismiss any open popover anchor immediately when the macOS main window
    /// closes to the Dock while keeping active transfer jobs & history intact.
    pub fn prepare_for_background(&mut self) {
        self.open = false;
        self.anchor = None;
    }

    /// Number of records currently held.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Number of transfers currently running or paused.
    pub fn active_count(&self) -> usize {
        self.jobs.len()
    }
}

impl Render for TransferCenter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Retire completed jobs before the anchor check so a finished job is
        // filed into history even while the panel is closed.
        self.retire_finished();

        let popover = Popover::new(
            "sftp-transfer-panel",
            self.open,
            self.anchor,
            PopoverConfig::below(size(px(PANEL_W), px(PANEL_H)))
                .align(PopoverAlign::Start)
                .align_offset(px(12.0))
                .viewport_margin(px(10.0))
                .gap_below(px(20.0))
                .gap_above(px(14.0))
                .duration(duration_popover())
                .transition(EASE_FLUID),
        )
        .sample(window, cx);
        if !popover.is_mounted() {
            self.anchor = None;
            return div().into_any_element();
        }
        let open = self.open;
        let entity = cx.entity().downgrade();
        let active = self.jobs.len();
        let record_count = self.records.len();
        let controllable_jobs = self
            .jobs
            .iter()
            .filter(|j| !j.control.is_cancelled())
            .count();
        let all_paused = controllable_jobs > 0
            && self
                .jobs
                .iter()
                .filter(|j| !j.control.is_cancelled())
                .all(|j| j.control.is_paused());

        // Snapshot the merged row list (active section + jobs, then history
        // section + records) plus the per-item heights the virtual list needs.
        let mut rows: Vec<TransferRow> = Vec::with_capacity(active + record_count + 2);
        let mut sizes: Vec<Size<Pixels>> = Vec::with_capacity(active + record_count + 2);

        if active > 0 {
            rows.push(TransferRow::Section {
                label: t!("sftp.progress.transfer").to_string().into(),
                count: Some(active),
                accent: Some(color_accent()),
            });
            sizes.push(Size {
                width: px(0.0),
                height: px(SECTION_ROW_HEIGHT),
            });
            for job in &self.jobs {
                rows.push(TransferRow::Job(job.clone()));
                sizes.push(Size {
                    width: px(0.0),
                    height: px(JOB_ROW_HEIGHT),
                });
            }
        }

        if record_count > 0 {
            rows.push(TransferRow::Section {
                label: t!("sftp.history_title").to_string().into(),
                count: None,
                accent: None,
            });
            sizes.push(Size {
                width: px(0.0),
                height: px(SECTION_ROW_HEIGHT),
            });
            for record in &self.records {
                rows.push(TransferRow::Record(record.clone()));
                sizes.push(Size {
                    width: px(0.0),
                    height: px(RECORD_ROW_HEIGHT),
                });
            }
        }

        let rows = Rc::new(rows);

        let body: AnyElement = if rows.is_empty() {
            render_empty_state().into_any_element()
        } else {
            let scroll_handle = self.scroll_handle.clone();
            let list = v_virtual_list(cx.entity(), "sftp-transfer-list", Rc::new(sizes), {
                let rows = rows.clone();
                move |_this, range, _window, cx| {
                    let entity = cx.entity().downgrade();
                    range
                        .map(|i| match &rows[i] {
                            TransferRow::Section {
                                label,
                                count,
                                accent,
                            } => render_section_header(label.clone(), *count, *accent)
                                .into_any_element(),
                            TransferRow::Job(job) => render_job_row(job.clone(), entity.clone()),
                            TransferRow::Record(record) => {
                                render_history_row(i, record.clone()).into_any_element()
                            }
                        })
                        .collect::<Vec<_>>()
                }
            })
            .track_scroll(&scroll_handle);
            div()
                .relative()
                .w_full()
                .flex_1()
                .min_h_0()
                .py_1()
                .child(list)
                .child(ScrollbarOverlay::vertical(
                    "sftp-transfer-center-scrollbar",
                    scroll_handle.clone(),
                ))
                .into_any_element()
        };

        render_panel(
            popover,
            open,
            body,
            active,
            controllable_jobs > 0,
            all_paused,
            record_count,
            self.tooltip.clone(),
            entity,
        )
        .into_any_element()
    }
}

/// Render the transfer panel anchored near the clicked trigger using
/// `gpui_animation::preset::popover` (opacity fade + directional vertical
/// slide without scaling).
#[allow(clippy::too_many_arguments)]
fn render_panel(
    popover: PopoverSample,
    open: bool,
    body: AnyElement,
    active: usize,
    has_controllable_jobs: bool,
    all_paused: bool,
    record_count: usize,
    tooltip: Entity<TooltipController>,
    entity: WeakEntity<TransferCenter>,
) -> impl IntoElement {
    let overlay_id = ElementId::Name("sftp-transfer-overlay".into());
    let panel_id = ElementId::Name("sftp-transfer-panel".into());

    div()
        .id(overlay_id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .when(open, {
            let entity = entity.clone();
            move |el| {
                el.occlude().on_click(move |_e, _w, cx| {
                    let _ = entity.update(cx, |this, cx| this.hide(cx));
                })
            }
        })
        .child(
            div()
                .id(panel_id)
                .with_popover(popover)
                .flex()
                .flex_col()
                .bg(rgb(command_bg()))
                .border_1()
                .border_color(rgb(command_border()))
                .rounded(RADIUS_LG)
                .shadow_lg()
                .overflow_hidden()
                .when(open, |el| {
                    el.on_click(|_e, _w, cx| {
                        cx.stop_propagation();
                    })
                })
                .child(render_header(
                    active,
                    has_controllable_jobs,
                    all_paused,
                    record_count,
                    tooltip,
                    entity,
                ))
                .child(body),
        )
}

fn render_header(
    active: usize,
    has_controllable_jobs: bool,
    all_paused: bool,
    record_count: usize,
    tooltip: Entity<TooltipController>,
    entity: WeakEntity<TransferCenter>,
) -> impl IntoElement {
    let accent = color_accent();
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .px_3p5()
        .py_2p5()
        .border_b_1()
        .border_color(rgb(border()))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded(RADIUS_SM)
                        .bg(rgba((accent << 8) | 0x1E))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path("icons/arrow-up-down.svg")
                                .size(px(13.0))
                                .text_color(rgb(accent)),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(text_primary()))
                        .whitespace_nowrap()
                        .child(t!("sftp.transfers_title").to_string()),
                )
                .when(active > 0, |el| {
                    el.child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(rgba((accent << 8) | 0x2B))
                            .font_family(mono_font())
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(accent))
                            .child(active.to_string()),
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
                .when(has_controllable_jobs, |el| {
                    let pause_entity = entity.clone();
                    let cancel_entity = entity.clone();
                    el.child(render_pause_all_button(all_paused, move |_w, cx| {
                        let _ = pause_entity.update(cx, |this, cx| this.toggle_pause_all(cx));
                    }))
                    .child(header_pill_button(
                        "sftp-transfer-cancel-all",
                        "icons/x.svg",
                        t!("sftp.transfer_cancel_all").to_string(),
                        text_muted(),
                        Some(term_red()),
                        move |_e, _w, cx| {
                            let _ = cancel_entity.update(cx, |this, cx| this.cancel_all(cx));
                        },
                    ))
                })
                .when(record_count > 0, |el| {
                    let entity = entity.clone();
                    el.child(header_icon_button(
                        "sftp-transfer-clear",
                        "icons/trash.svg",
                        text_muted(),
                        Some(term_red()),
                        t!("sftp.transfer_clear_history").to_string(),
                        tooltip,
                        move |_e, _w, cx| {
                            let _ = entity.update(cx, |this, cx| this.clear_history(cx));
                        },
                    ))
                }),
        )
}

/// Pause-all / Resume-all toggle button in the transfer popover header.
/// Mirrors the Sync Input toolbar button (`Button::animated_label` + amber
/// `selected` state) so switching between "Pause All" and "Resume All" smoothly
/// morphs width, cross-fades the label, and eases bg/border/text colors.
fn render_pause_all_button(
    all_paused: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let rest_bg = ((surface_hover() & 0x00FF_FFFF) << 8) | 0x00;
    let active_bg = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x2B;
    let hover_bg = if all_paused {
        ((term_yellow() & 0x00FF_FFFF) << 8) | 0x42
    } else {
        ((surface_hover() & 0x00FF_FFFF) << 8) | 0xFF
    };
    let rest_border = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x00;
    let active_border = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x99;

    Button::new("sftp-transfer-pause-all")
        .tab()
        .icon(if all_paused {
            "icons/play.svg"
        } else {
            "icons/pause.svg"
        })
        .icon_size(px(11.5))
        .icon_color(if all_paused {
            term_yellow()
        } else {
            text_muted()
        })
        .text_selected_color(term_yellow())
        .selected(all_paused)
        .animated_label(
            t!("sftp.transfer_pause_all").to_string(),
            t!("sftp.transfer_resume_all").to_string(),
        )
        .bg(rest_bg)
        .bg_hover(hover_bg)
        .bg_selected(active_bg)
        .border_color(rest_border)
        .border_selected_color(active_border)
        .centered(true)
        .w_auto()
        .h(px(24.0))
        .px_2()
        .rounded(RADIUS_SM)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .on_click(move |_e, w, cx| {
            on_click(w, cx);
        })
}

/// Per-job Pause / Resume toggle button using the same eased amber selection
/// transition as [`render_pause_all_button`].
fn render_job_pause_button(
    id: String,
    paused: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let rest_bg = ((surface_active() & 0x00FF_FFFF) << 8) | 0x00;
    let active_bg = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x2B;
    let hover_bg = if paused {
        ((term_yellow() & 0x00FF_FFFF) << 8) | 0x42
    } else {
        ((surface_active() & 0x00FF_FFFF) << 8) | 0xFF
    };
    let rest_border = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x00;
    let active_border = ((term_yellow() & 0x00FF_FFFF) << 8) | 0x99;

    Button::new(ElementId::Name(id.into()))
        .tab()
        .icon(if paused {
            "icons/play.svg"
        } else {
            "icons/pause.svg"
        })
        .icon_size(px(12.5))
        .icon_color(if paused { term_yellow() } else { text_muted() })
        .selected(paused)
        .bg(rest_bg)
        .bg_hover(hover_bg)
        .bg_selected(active_bg)
        .border_color(rest_border)
        .border_selected_color(active_border)
        .centered(true)
        .size(px(24.0))
        .px_0()
        .rounded(RADIUS_SM)
        .on_click(on_click)
        .into_any_element()
}

fn header_pill_button(
    id: &'static str,
    icon: &'static str,
    label: String,
    rest_color: u32,
    hover_accent: Option<u32>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let btn_id = ElementId::Name(id.into());
    let group_name: SharedString = id.into();
    let hover_bg = hover_accent
        .map(|c| rgba((c << 8) | 0x24))
        .unwrap_or_else(|| rgb(surface_hover()).into());
    let hover_fg = hover_accent.unwrap_or_else(text_primary);
    div()
        .id(btn_id.clone())
        .group(group_name.clone())
        .flex()
        .flex_row()
        .items_center()
        .gap_1()
        .h(px(24.0))
        .px_2()
        .rounded(RADIUS_SM)
        .cursor_pointer()
        .bg(rgba(0x00000000))
        .with_transition(btn_id)
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rgba(0x00000000))
            }
        })
        .on_click(on_click)
        .child(
            svg()
                .path(icon)
                .size(px(11.5))
                .flex_shrink_0()
                .text_color(rgb(rest_color))
                .group_hover(group_name.clone(), move |s| s.text_color(rgb(hover_fg))),
        )
        .child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(rest_color))
                .whitespace_nowrap()
                .group_hover(group_name, move |s| s.text_color(rgb(hover_fg)))
                .child(label),
        )
}

fn header_icon_button(
    id: &'static str,
    icon: &'static str,
    rest_color: u32,
    hover_accent: Option<u32>,
    tooltip_text: String,
    tooltip: Entity<TooltipController>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let btn_id = ElementId::Name(id.into());
    let group_name: SharedString = id.into();
    let hover_bg = hover_accent
        .map(|c| rgba((c << 8) | 0x24))
        .unwrap_or_else(|| rgb(surface_hover()).into());
    let hover_fg = hover_accent.unwrap_or_else(text_primary);
    let tooltip_for_click = tooltip.clone();
    div()
        .id(btn_id.clone())
        .group(group_name.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .rounded(RADIUS_SM)
        .cursor_pointer()
        .bg(rgba(0x00000000))
        .with_transition(btn_id)
        .on_hover(move |hovered, w, cx| {
            if *hovered {
                tooltip.update(cx, |t, cx| {
                    t.show(tooltip_text.clone(), w.mouse_position(), cx);
                });
            } else {
                tooltip.update(cx, |t, cx| t.hide(cx));
            }
        })
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rgba(0x00000000))
            }
        })
        .on_click(move |e, w, cx| {
            tooltip_for_click.update(cx, |t, cx| t.dismiss(cx));
            on_click(e, w, cx);
        })
        .child(
            svg()
                .path(icon)
                .size(px(13.0))
                .text_color(rgb(rest_color))
                .group_hover(group_name, move |s| s.text_color(rgb(hover_fg))),
        )
}

fn render_empty_state() -> impl IntoElement {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2p5()
        .px_6()
        .child(
            div()
                .size(px(40.0))
                .rounded_full()
                .bg(rgba((surface_hover() << 8) | 0x99))
                .border_1()
                .border_color(rgb(border()))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    svg()
                        .path("icons/arrow-up-down.svg")
                        .size(px(18.0))
                        .text_color(rgb(text_muted())),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(t!("sftp.history_empty").to_string()),
        )
}

fn render_section_header(
    label: SharedString,
    count: Option<usize>,
    accent: Option<u32>,
) -> impl IntoElement {
    div()
        .w_full()
        .h(px(SECTION_ROW_HEIGHT))
        .px_3p5()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .when_some(accent, |el, color| {
                    el.child(div().size(px(6.0)).rounded_full().bg(rgb(color)))
                })
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(text_muted()))
                        .child(label),
                ),
        )
        .when_some(count, |el, n| {
            el.child(
                div()
                    .font_family(mono_font())
                    .text_size(px(11.0))
                    .text_color(rgb(text_muted()))
                    .opacity(0.75)
                    .child(n.to_string()),
            )
        })
}

/// One active transfer card: Material file-type icon with a corner direction
/// badge on the left, filename + pill progress bar + stage/bytes in the
/// middle, and pause / cancel buttons on the right.
fn render_job_row(job: TransferJob, entity: WeakEntity<TransferCenter>) -> AnyElement {
    let (dir_icon, kind_color) = kind_icon(job.kind);
    let paused = job.control.is_paused();
    let cancelled = job.control.is_cancelled();
    let (done, total) = job.control.progress();
    let ratio = if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    };
    let bar_color = if cancelled {
        term_red()
    } else if paused {
        term_yellow()
    } else {
        kind_color
    };

    // Cancelled wins over paused so a paused-then-cancelled job reads as
    // "cancelling", not "paused".
    let state_label = if cancelled {
        t!("sftp.transfer_cancelling").to_string()
    } else if paused {
        t!("sftp.transfer_paused").to_string()
    } else {
        stage_label(job.control.stage())
    };
    let byte_label = if total > 0 {
        Some(crate::layouts::toolbar::format_byte_ratio(done, total))
    } else {
        None
    };
    let pct_label = if total > 0 {
        Some(format!("{}%", (ratio * 100.0).round() as u32))
    } else {
        None
    };

    let file_icon_path = file_type_icon(&job.label, false);

    div()
        .w_full()
        .h(px(JOB_ROW_HEIGHT))
        .px_2p5()
        .py_1()
        .child(
            div()
                .size_full()
                .px_2p5()
                .py_1p5()
                .rounded(RADIUS_MD)
                .bg(rgba((surface_hover() << 8) | 0x66))
                .border_1()
                .border_color(rgb(border()))
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                // File-type icon well + directional badge
                .child(
                    div()
                        .relative()
                        .size(px(32.0))
                        .flex_shrink_0()
                        .rounded(RADIUS_SM)
                        .bg(rgb(bg_base()))
                        .border_1()
                        .border_color(rgb(border()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(color_icon(file_icon_path, px(18.0)))
                        .child(
                            div()
                                .absolute()
                                .bottom(px(-3.0))
                                .right(px(-3.0))
                                .size(px(14.0))
                                .rounded_full()
                                .bg(rgb(bar_color))
                                .border_1()
                                .border_color(rgb(command_bg()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    svg()
                                        .path(dir_icon)
                                        .size(px(8.5))
                                        .text_color(rgb(bg_base())),
                                ),
                        ),
                )
                // Filename + pill progress bar + stage / bytes footer
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(text_primary()))
                                        .whitespace_nowrap()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .child(job.label.clone()),
                                )
                                .when_some(pct_label, |el, pct| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(mono_font())
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(bar_color))
                                            .child(pct),
                                    )
                                }),
                        )
                        // Rounded pill progress track
                        .child(
                            div()
                                .w_full()
                                .h(px(4.0))
                                .rounded_full()
                                .bg(rgba((border() << 8) | 0xDD))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .w(DefiniteLength::Fraction(if total > 0 {
                                            ratio as f32
                                        } else {
                                            0.25
                                        }))
                                        .bg(rgb(bar_color))
                                        .when(total == 0, |el| el.opacity(0.45)),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(rgb(if cancelled {
                                            term_red()
                                        } else if paused {
                                            term_yellow()
                                        } else {
                                            text_muted()
                                        }))
                                        .child(state_label),
                                )
                                .when_some(byte_label, |el, bytes| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(mono_font())
                                            .text_size(px(11.0))
                                            .text_color(rgb(text_muted()))
                                            .child(bytes),
                                    )
                                }),
                        ),
                )
                // Pause / resume and cancel controls (hidden once cancelled)
                .when(!cancelled, |el| {
                    let pause_control = job.control.clone();
                    let pause_entity = entity.clone();
                    let cancel_control = job.control.clone();
                    let cancel_entity = entity.clone();
                    el.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .flex_shrink_0()
                            .child(render_job_pause_button(
                                format!("sftp-job-pause-{}", job.id),
                                paused,
                                move |_e, _w, cx| {
                                    pause_control.toggle_pause();
                                    let _ = pause_entity.update(cx, |_, cx| cx.notify());
                                },
                            ))
                            .child(action_button(
                                format!("sftp-job-cancel-{}", job.id),
                                "icons/close.svg",
                                text_muted(),
                                Some(term_red()),
                                move |_e, _w, cx| {
                                    cancel_control.cancel();
                                    let _ = cancel_entity.update(cx, |_, cx| cx.notify());
                                },
                            )),
                    )
                }),
        )
        .into_any_element()
}

/// Ghost icon button used by active transfer cards.
fn action_button(
    id: String,
    icon: &'static str,
    rest_color: u32,
    hover_accent: Option<u32>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let group_name: SharedString = id.clone().into();
    let btn_id = ElementId::Name(id.into());
    let hover_bg = hover_accent
        .map(|c| rgba((c << 8) | 0x26))
        .unwrap_or_else(|| rgb(surface_active()).into());
    let hover_fg = hover_accent.unwrap_or_else(text_primary);
    div()
        .id(btn_id.clone())
        .group(group_name.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(24.0))
        .flex_shrink_0()
        .rounded(RADIUS_SM)
        .cursor_pointer()
        .bg(rgba(0x00000000))
        .with_transition(btn_id)
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rgba(0x00000000))
            }
        })
        .on_click(on_click)
        .child(
            svg()
                .path(icon)
                .size(px(12.5))
                .text_color(rgb(rest_color))
                .group_hover(group_name, move |s| s.text_color(rgb(hover_fg))),
        )
        .into_any_element()
}

fn render_history_row(idx: usize, record: TransferRecord) -> impl IntoElement {
    let (op_icon, kind_color) = kind_icon(record.kind);
    let kind_text = kind_label(record.kind);
    let (status_icon, status_color) = if record.success {
        ("icons/circle-check.svg", term_green())
    } else {
        ("icons/circle-x.svg", term_red())
    };
    let message = crate::layouts::toolbar::truncate_path_middle(&record.message, 46);
    let time_label = format_local_time(record.finished_at);
    let row_id = ElementId::Name(format!("history-row-{}", idx).into());

    let is_folder_op = matches!(
        record.kind,
        SftpTransferKind::Mkdir | SftpTransferKind::Navigate
    );
    let subject_name = extract_subject_name(&record.message);
    let leading_icon: AnyElement = if record.success || is_folder_op {
        color_icon(file_type_icon(subject_name, is_folder_op), px(16.0)).into_any_element()
    } else {
        svg()
            .path(op_icon)
            .size(px(14.0))
            .text_color(rgb(term_red()))
            .into_any_element()
    };

    let hover_bg = rgba((surface_hover() << 8) | 0x88);
    let rest_bg = rgba((surface_hover() << 8) | 0x00);

    div()
        .w_full()
        .h(px(RECORD_ROW_HEIGHT))
        .px_2p5()
        .py_0p5()
        .child(
            div()
                .id(row_id.clone())
                .size_full()
                .px_2()
                .rounded(RADIUS_MD)
                .bg(rest_bg)
                .with_transition(row_id)
                .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
                    if *hovered {
                        el.bg(hover_bg)
                    } else {
                        el.bg(rest_bg)
                    }
                })
                .flex()
                .flex_row()
                .items_center()
                .gap_2p5()
                // Material file-type icon in a soft rounded well
                .child(
                    div()
                        .size(px(26.0))
                        .flex_shrink_0()
                        .rounded(RADIUS_SM)
                        .bg(rgba((surface_hover() << 8) | 0x77))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(leading_icon),
                )
                // Two-line file name + operation metadata
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if record.success {
                                    text_primary()
                                } else {
                                    term_red()
                                }))
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(message),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .text_size(px(11.0))
                                .text_color(rgb(text_muted()))
                                .child(
                                    svg()
                                        .path(op_icon)
                                        .size(px(10.5))
                                        .flex_shrink_0()
                                        .text_color(rgb(kind_color)),
                                )
                                .child(kind_text)
                                .child("·")
                                .child(div().font_family(mono_font()).child(time_label)),
                        ),
                )
                // Crisp trailing status icon
                .child(
                    svg()
                        .path(status_icon)
                        .size(px(14.5))
                        .flex_shrink_0()
                        .text_color(rgb(status_color)),
                ),
        )
}

/// Extract the best filename candidate from a transfer record message so
/// Material file-type icon resolution works for bare names, full paths, and
/// `"foo.zip · Cancelled"` messages alike.
fn extract_subject_name(message: &str) -> &str {
    let head = message.split(" · ").next().unwrap_or(message).trim();
    head.rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(head)
}

fn kind_icon(kind: SftpTransferKind) -> (&'static str, u32) {
    match kind {
        SftpTransferKind::Download => ("icons/download.svg", term_blue()),
        SftpTransferKind::Upload => ("icons/upload.svg", term_green()),
        SftpTransferKind::Rename => ("icons/square-pen.svg", term_yellow()),
        SftpTransferKind::Edit => ("icons/square-pen.svg", term_blue()),
        SftpTransferKind::Delete => ("icons/trash.svg", term_red()),
        SftpTransferKind::Mkdir => ("icons/folder.svg", term_yellow()),
        SftpTransferKind::Navigate => ("icons/folder.svg", term_red()),
    }
}

fn kind_label(kind: SftpTransferKind) -> String {
    match kind {
        SftpTransferKind::Download => t!("sftp.progress.download").to_string(),
        SftpTransferKind::Upload => t!("sftp.progress.upload").to_string(),
        SftpTransferKind::Rename => t!("sftp.rename").to_string(),
        SftpTransferKind::Edit => t!("sftp.edit").to_string(),
        SftpTransferKind::Delete => t!("sftp.delete").to_string(),
        SftpTransferKind::Mkdir => t!("sftp.mkdir").to_string(),
        SftpTransferKind::Navigate => t!("sftp.enter").to_string(),
    }
}

/// Human-readable label for the control's stage id.
fn stage_label(stage: u8) -> String {
    match stage {
        crabport_sftp::STAGE_COMPRESS => t!("sftp.progress.compress").to_string(),
        crabport_sftp::STAGE_TRANSFER => t!("sftp.progress.transfer").to_string(),
        crabport_sftp::STAGE_DECOMPRESS => t!("sftp.progress.decompress").to_string(),
        crabport_sftp::STAGE_CLEANUP => t!("sftp.progress.cleanup").to_string(),
        // `STAGE_NONE` and anything unknown: the transfer is queued but hasn't
        // reported a stage yet.
        _ => t!("sftp.transfer_waiting").to_string(),
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Human-readable subject for a job row: the path's final component, so the
/// panel reads as a list of file *names* rather than full paths. Falls back
/// to the whole path when it has no file name (e.g. a bare `/`).
///
/// Public so the surfaces that start transfers (the SFTP tab's panel
/// callbacks and the terminal tab's right-hand SFTP panel) label jobs the
/// same way.
pub fn transfer_label(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// Format a Unix timestamp as a short local-time string (HH:MM:SS).
/// Uses `chrono` so the user's timezone + DST are respected.
fn format_local_time(secs: i64) -> String {
    use chrono::TimeZone;
    if secs <= 0 {
        return "--:--:--".to_string();
    }
    match chrono::Local.timestamp_opt(secs, 0) {
        chrono::LocalResult::Single(t) => t.format("%H:%M:%S").to_string(),
        _ => "--:--:--".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::extract_subject_name;

    #[core::prelude::v1::test]
    fn extracts_filename_from_paths_and_cancelled_labels() {
        assert_eq!(extract_subject_name("/var/log/nginx/access.log"), "access.log");
        assert_eq!(extract_subject_name("C:\\Users\\demo\\archive.tar.gz"), "archive.tar.gz");
        assert_eq!(extract_subject_name("deploy.sh · Cancelled"), "deploy.sh");
        assert_eq!(extract_subject_name("package.json"), "package.json");
    }
}
