//! Concrete bottom-toolbar rendering for the **terminal** tab.
//!
//! This module is the bridge between the generic toolbar framework
//! ([`crate::layouts::toolbar`]) and the terminal-tab's data: it knows how
//! to turn a [`TerminalToolbarInput`] (status + metrics + SFTP progress)
//! into a list of [`ToolbarSlot`]s, each of which renders one chip.
//!
//! The framework handles layout, the open/close height animation, and the
//! gear-button context menu that toggles each slot's visibility. The
//! persistence of the toggle state lives in
//! `[appearance.terminal.toolbar]` (see `crabport_core::config`).
//!
//! Slots, in left-to-right order:
//!   1. `latency`  — connection dot + RTT
//!   2. `memory`   — used/total bar
//!   3. `cpu`      — usage % (and load avg on Unix)
//!   4. `disk`     — used/total bar for the primary disk
//!   5. `network`  — ↑/↓ rates
//!   6. `sftp_progress` (right-aligned) — in-flight SFTP transfer chip

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;

use crabport_terminal::terminal::{
    CpuStats, DiskStats, MemoryStats, NetworkStats, RemoteMetrics, RemoteStatus, SftpTransferBytes,
    SftpTransferKind, SftpTransferStage,
};
use crabport_core::t;

use crate::color::*;
use crate::components::context_menu::ContextMenuController;
use crate::layouts::toolbar::{
    BAR_HEIGHT, BAR_WIDTH, ToolbarProps, ToolbarSlot, color_accent, format_byte_ratio,
    format_memory, format_rate, human_bytes, status_color, truncate_path_middle,
};
use crate::motion::{
    EASE_FLUID, EASE_LINEAR, EASE_OUT, RADIUS_SM, duration_moderate, duration_slow,
};
use crate::views::terminal::SftpProgress;

// ---------------------------------------------------------------------------
// TerminalToolbarInput — what the caller (content.rs) passes in
// ---------------------------------------------------------------------------

/// Everything the terminal toolbar needs to render one frame.
///
/// `show_metrics` mirrors the old `render_terminal_toolbar` flag — false
/// for the SFTP tab (which has no monitor of its own), true for terminal
/// tabs. SFTP tabs still pass an `sftp_progress` value and let the
/// framework render just that chip.
#[derive(Clone)]
pub struct TerminalToolbarInput {
    pub show_metrics: bool,
    pub status: RemoteStatus,
    pub metrics: RemoteMetrics,
    pub sftp_progress: Option<SftpProgress>,
    /// Optional mount point pinned by the user from the disk popover.
    /// `None` (default) displays the aggregated sum across all disks.
    pub disk_selected_mount: Option<String>,
    /// Whether the toolbar disk popover is currently open (used to highlight
    /// the disk chip while open).
    pub disk_popover_open: bool,
}

impl Default for TerminalToolbarInput {
    fn default() -> Self {
        Self {
            show_metrics: false,
            status: RemoteStatus::Local,
            metrics: RemoteMetrics::default(),
            sftp_progress: None,
            disk_selected_mount: None,
            disk_popover_open: false,
        }
    }
}

impl TerminalToolbarInput {
    pub fn new(
        show_metrics: bool,
        status: RemoteStatus,
        metrics: RemoteMetrics,
        sftp_progress: Option<SftpProgress>,
    ) -> Self {
        Self {
            show_metrics,
            status,
            metrics,
            sftp_progress,
            disk_selected_mount: None,
            disk_popover_open: false,
        }
    }

    pub fn disk_popover_state(
        mut self,
        selected_mount: Option<String>,
        open: bool,
    ) -> Self {
        self.disk_selected_mount = selected_mount;
        self.disk_popover_open = open;
        self
    }
}

// ---------------------------------------------------------------------------
// render_terminal_toolbar — entry point called from content.rs
// ---------------------------------------------------------------------------

/// Build the terminal-tab toolbar.
///
/// `on_toggle` flips the visibility of a slot (by id) and is responsible
/// for persisting the change. `context_menu` is the global controller used
/// to show the gear menu; pass `None` to hide the gear entirely.
///
/// `trailing` is a list of extra right-aligned elements rendered *before*
/// the gear button. Callers that don't have toolbar-internal actions
/// (toggles, status chips that aren't slot-controlled) should pass an
/// empty vec. The SFTP tab uses this to inject its "transfer history"
/// toggle button without the terminal toolbar knowing about SFTP.
pub fn render_terminal_toolbar(
    input: TerminalToolbarInput,
    context_menu: Option<Entity<ContextMenuController>>,
    trailing: Vec<AnyElement>,
    // Invoked when the user clicks the disk chip. Opens the multi-disk popover
    // anchored at the click position.
    on_disk_click: Option<std::rc::Rc<dyn Fn(Point<Pixels>, &mut App)>>,
    // Invoked when the user clicks the in-flight transfer chip. The caller
    // opens the transfer panel anchored at the click position. `None` keeps
    // the chip read-only.
    on_progress_click: Option<std::rc::Rc<dyn Fn(Point<Pixels>, &mut App)>>,
    on_toggle: impl Fn(&str, &mut App) + 'static,
) -> impl IntoElement {
    // Read the current per-slot visibility from config via zero-copy borrow
    // (avoids deep-cloning the entire `AppConfig` on every frame).
    let vis = crabport_core::config::with(|cfg| cfg.appearance.terminal.toolbar.clone());

    let mut props = ToolbarProps::new(on_toggle);
    if let Some(cm) = context_menu {
        props = props.context_menu(cm);
    }
    for el in trailing {
        props = props.trailing(el);
    }

    // Order matters — this is the left-to-right display order.
    props = props.slot(latency_slot(
        input.show_metrics,
        input.status,
        input.metrics.latency_ms,
        vis.latency,
    ));
    props = props.slot(cpu_slot(input.show_metrics, input.metrics.cpu, vis.cpu));
    props = props.slot(memory_slot(
        input.show_metrics,
        input.metrics.memory,
        vis.memory,
    ));
    props = props.slot(disk_slot(
        input.show_metrics,
        input.metrics.disk,
        input.disk_selected_mount,
        input.disk_popover_open,
        vis.disk,
        on_disk_click,
    ));
    props = props.slot(network_slot(
        input.show_metrics,
        input.metrics.network,
        vis.network,
    ));
    props = props.slot(sftp_progress_slot(
        input.sftp_progress.clone(),
        vis.sftp_progress,
        on_progress_click,
    ));

    crate::layouts::toolbar::render_toolbar(props)
}

// ---------------------------------------------------------------------------
// Latency slot
// ---------------------------------------------------------------------------

fn latency_slot(
    show_metrics: bool,
    status: RemoteStatus,
    latency_ms: Option<u32>,
    visible: bool,
) -> ToolbarSlot {
    ToolbarSlot::new(
        "latency",
        t!("toolbar.latency").to_string(),
        visible,
        move || {
            if !show_metrics {
                return None;
            }
            Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(50.0))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded_full()
                            .bg(rgb(status_color(status))),
                    )
                    .child(div().text_xs().child(match latency_ms {
                        Some(ms) => format!("{}ms", ms),
                        None => "—".into(),
                    }))
                    .into_any_element(),
            )
        },
    )
}

// ---------------------------------------------------------------------------
// Memory slot
// ---------------------------------------------------------------------------

fn memory_slot(show_metrics: bool, memory: Option<MemoryStats>, visible: bool) -> ToolbarSlot {
    ToolbarSlot::new(
        "memory",
        t!("toolbar.memory").to_string(),
        visible,
        move || {
            if !show_metrics {
                return None;
            }
            let mem = memory?;
            if mem.total == 0 {
                return None;
            }
            let ratio = (mem.used as f64 / mem.total as f64).clamp(0.0, 1.0);
            let filled_w = BAR_WIDTH * ratio as f32;
            Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(180.0))
                    .child(
                        svg()
                            .path("icons/terminal-toolbar/memory-stick.svg")
                            .size(px(14.0))
                            .text_color(rgb(text_muted())),
                    )
                    // Progress bar
                    .child(
                        div()
                            .w(px(BAR_WIDTH))
                            .h(px(BAR_HEIGHT))
                            .rounded(px(2.0))
                            .bg(rgb(border()))
                            .child(
                                div()
                                    .id("memory-bar-fill")
                                    .h_full()
                                    .rounded(px(2.0))
                                    .bg(rgb(color_accent()))
                                    .with_transition("memory-bar-fill")
                                    .transition_when(true, duration_slow(), EASE_OUT, move |el| {
                                        el.w(px(filled_w))
                                    }),
                            ),
                    )
                    .child(div().text_xs().child(format_memory(mem.used, mem.total)))
                    .into_any_element(),
            )
        },
    )
}

// ---------------------------------------------------------------------------
// CPU slot — NEW
// ---------------------------------------------------------------------------

fn cpu_slot(show_metrics: bool, cpu: Option<CpuStats>, visible: bool) -> ToolbarSlot {
    ToolbarSlot::new("cpu", t!("toolbar.cpu").to_string(), visible, move || {
        if !show_metrics {
            return None;
        }
        let cpu = cpu?;
        // Render the percentage as a small bar + a numeric label.
        let ratio = (cpu.usage_pct / 100.0).clamp(0.0, 1.0);
        let filled_w = BAR_WIDTH * ratio as f32;
        let label = format!("{:.0}%", cpu.usage_pct);
        // Pick a fill color based on usage: green under 60%, yellow
        // 60–85%, red above. This gives a quick visual cue when a
        // box is under heavy load without requiring the user to read
        // the number.
        let fill_color = if cpu.usage_pct >= 85.0 {
            term_red()
        } else if cpu.usage_pct >= 60.0 {
            term_yellow()
        } else {
            color_accent()
        };
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w(px(100.0))
                .child(
                    svg()
                        .path("icons/cpu.svg")
                        .size(px(14.0))
                        .text_color(rgb(text_muted())),
                )
                .child(
                    div()
                        .w(px(BAR_WIDTH))
                        .h(px(BAR_HEIGHT))
                        .rounded(px(2.0))
                        .bg(rgb(border()))
                        .child(
                            div()
                                .id("cpu-bar-fill")
                                .h_full()
                                .rounded(px(2.0))
                                .bg(rgb(fill_color))
                                .with_transition("cpu-bar-fill")
                                .transition_when(true, duration_slow(), EASE_OUT, move |el| {
                                    el.w(px(filled_w))
                                }),
                        ),
                )
                .child(div().text_xs().child(label))
                .into_any_element(),
        )
    })
}

// ---------------------------------------------------------------------------
// Disk slot — aggregated by default, click to inspect / pick volumes
// ---------------------------------------------------------------------------

/// Pressure color band shared between the toolbar disk chip and the disk
/// popover: accent under 70%, yellow 70–90%, red at 90%+.
pub(crate) fn disk_pressure_color(ratio: f64) -> u32 {
    if ratio >= 0.90 {
        term_red()
    } else if ratio >= 0.70 {
        term_yellow()
    } else {
        color_accent()
    }
}

/// Compact display label for a pinned single mount point on the toolbar chip.
fn short_mount_label(mount: &str) -> String {
    if mount == "/" || mount.len() <= 10 {
        return mount.to_string();
    }
    if let Some(leaf) = mount.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next() {
        if !leaf.is_empty() {
            return truncate_path_middle(leaf, 12);
        }
    }
    truncate_path_middle(mount, 12)
}

fn disk_slot(
    show_metrics: bool,
    disk: Option<DiskStats>,
    selected_mount: Option<String>,
    popover_open: bool,
    visible: bool,
    on_click: Option<std::rc::Rc<dyn Fn(Point<Pixels>, &mut App)>>,
) -> ToolbarSlot {
    ToolbarSlot::new("disk", t!("toolbar.disk").to_string(), visible, move || {
        if !show_metrics {
            return None;
        }
        let disk = disk.as_ref()?;
        if disk.total == 0 {
            return None;
        }

        // Default to the aggregated (summed) usage across all volumes; if the
        // user pinned a specific mount point in the popover and it is present,
        // display that volume instead.
        let pinned = selected_mount
            .as_deref()
            .and_then(|mp| disk.find_mount(mp));
        let (used, total, mount_tag) = match pinned {
            Some(entry) => (
                entry.used,
                entry.total,
                Some(short_mount_label(&entry.mount_point)),
            ),
            None => (disk.used, disk.total, None),
        };
        if total == 0 {
            return None;
        }

        let ratio = (used as f64 / total as f64).clamp(0.0, 1.0);
        let filled_w = BAR_WIDTH * ratio as f32;
        let fill_color = disk_pressure_color(ratio);
        let (used_val, used_unit) = human_bytes(used);
        let (total_val, total_unit) = human_bytes(total);
        let label = format!(
            "{:.1}{} / {:.1}{}",
            used_val, used_unit, total_val, total_unit
        );

        let rest_bg = if popover_open {
            rgba((surface_active() << 8) | 0xFF)
        } else {
            rgba((surface_active() << 8) | 0x00)
        };
        let hover_bg = if popover_open {
            rgba((btn_bg_hover() << 8) | 0xFF)
        } else {
            rgba((surface_active() << 8) | 0xE6)
        };
        let rest_border = if popover_open {
            rgba((border() << 8) | 0xFF)
        } else {
            rgba((border() << 8) | 0x00)
        };
        let hover_border = rgba((border() << 8) | 0xFF);
        let rest_text = rgb(if popover_open {
            text_primary()
        } else {
            text_muted()
        });
        let hover_text = rgb(text_primary());

        let chip = div()
            .id("toolbar-disk-chip")
            .h(px(22.0))
            .px_1p5()
            .rounded(RADIUS_SM)
            .border_1()
            .border_color(rest_border)
            .bg(rest_bg)
            .text_color(rest_text)
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .min_w(px(180.0))
            .when(on_click.is_some(), |el| el.cursor_pointer())
            .child(
                svg()
                    .path("icons/hard-drive.svg")
                    .size(px(14.0))
                    .flex_shrink_0()
                    .text_color(rgb(if popover_open {
                        text_primary()
                    } else {
                        text_muted()
                    })),
            )
            .when_some(mount_tag, |el, tag| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(rgb(text_primary()))
                        .whitespace_nowrap()
                        .child(tag),
                )
            })
            .child(
                div()
                    .w(px(BAR_WIDTH))
                    .h(px(BAR_HEIGHT))
                    .rounded(px(2.0))
                    .bg(rgb(border()))
                    .child(
                        div()
                            .id("disk-bar-fill")
                            .h_full()
                            .rounded(px(2.0))
                            .bg(rgb(fill_color))
                            .with_transition("disk-bar-fill")
                            .transition_when(true, duration_slow(), EASE_OUT, move |el| {
                                el.w(px(filled_w))
                            }),
                    ),
            )
            .child(div().text_xs().whitespace_nowrap().child(label));

        let el = if let Some(cb) = on_click.clone() {
            chip.with_transition("toolbar-disk-chip")
                .on_click(move |e, _w, cx| {
                    cb(e.position(), cx);
                    cx.stop_propagation();
                })
                .transition_on_hover(duration_moderate(), EASE_FLUID, move |hovered, el| {
                    if *hovered {
                        el.bg(hover_bg)
                            .border_color(hover_border)
                            .text_color(hover_text)
                    } else {
                        el.bg(rest_bg)
                            .border_color(rest_border)
                            .text_color(rest_text)
                    }
                })
                .into_any_element()
        } else {
            chip.into_any_element()
        };
        Some(el)
    })
}

// ---------------------------------------------------------------------------
// Network slot
// ---------------------------------------------------------------------------

fn network_slot(show_metrics: bool, network: Option<NetworkStats>, visible: bool) -> ToolbarSlot {
    ToolbarSlot::new(
        "network",
        t!("toolbar.network").to_string(),
        visible,
        move || {
            if !show_metrics {
                return None;
            }
            let net = network?;
            Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w(px(180.0))
                    // Upload
                    .child(
                        svg()
                            .path("icons/terminal-toolbar/arrow-up-to-line.svg")
                            .size(px(12.0))
                            .text_color(rgb(text_muted())),
                    )
                    .child(div().text_xs().child(format_rate(net.bytes_sent)))
                    // Download
                    .child(
                        svg()
                            .path("icons/terminal-toolbar/arrow-down-to-line.svg")
                            .size(px(12.0))
                            .text_color(rgb(text_muted())),
                    )
                    .child(div().text_xs().child(format_rate(net.bytes_recv)))
                    .into_any_element(),
            )
        },
    )
}

// ---------------------------------------------------------------------------
// SFTP progress slot
// ---------------------------------------------------------------------------

/// Common display data computed from an [`SftpProgress`] snapshot.
struct SftpProgressDisplay {
    kind_label: String,
    stage_label: String,
    stage_color: u32,
    icon_path: &'static str,
    detail: String,
}

impl SftpProgressDisplay {
    fn new(p: &SftpProgress) -> Self {
        let kind_label = match p.kind {
            SftpTransferKind::Download => t!("sftp.progress.download").to_string(),
            SftpTransferKind::Upload => t!("sftp.progress.upload").to_string(),
            SftpTransferKind::Rename => t!("sftp.rename").to_string(),
            SftpTransferKind::Edit => t!("sftp.progress.upload").to_string(),
            SftpTransferKind::Delete => t!("sftp.delete").to_string(),
            SftpTransferKind::Mkdir => t!("sftp.mkdir").to_string(),
            SftpTransferKind::Navigate => t!("sftp.enter").to_string(),
        };
        let (stage_label, stage_color) = match p.stage {
            SftpTransferStage::Compress => {
                (t!("sftp.progress.compress").to_string(), term_yellow())
            }
            SftpTransferStage::Transfer => {
                (t!("sftp.progress.transfer").to_string(), color_accent())
            }
            SftpTransferStage::Decompress => {
                (t!("sftp.progress.decompress").to_string(), term_yellow())
            }
            SftpTransferStage::CleanUp => (t!("sftp.progress.cleanup").to_string(), text_muted()),
        };
        let icon_path = match p.kind {
            SftpTransferKind::Download => "icons/terminal-toolbar/arrow-down-to-line.svg",
            SftpTransferKind::Upload => "icons/terminal-toolbar/arrow-up-to-line.svg",
            SftpTransferKind::Rename => "icons/terminal-toolbar/edit.svg",
            SftpTransferKind::Edit => "icons/terminal-toolbar/arrow-up-to-line.svg",
            SftpTransferKind::Delete => "icons/terminal-toolbar/arrow-up-to-line.svg",
            SftpTransferKind::Mkdir => "icons/terminal-toolbar/arrow-up-to-line.svg",
            SftpTransferKind::Navigate => "icons/folder.svg",
        };
        let detail = truncate_path_middle(&p.message, 40);
        Self {
            kind_label,
            stage_label,
            stage_color,
            icon_path,
            detail,
        }
    }
}

fn sftp_progress_slot(
    progress: Option<SftpProgress>,
    visible: bool,
    on_click: Option<std::rc::Rc<dyn Fn(Point<Pixels>, &mut App)>>,
) -> ToolbarSlot {
    ToolbarSlot::new(
        "sftp_progress",
        t!("toolbar.sftp_progress").to_string(),
        visible,
        move || {
            let p = progress.clone()?;
            let d = SftpProgressDisplay::new(&p);
            let bar = render_progress_bar(p.bytes, d.stage_color, "sftp-progress-bar-fill");
            let mut chip = div()
                .id("sftp-progress-chip")
                .flex()
                .flex_row()
                .items_center()
                .gap_1p5()
                .min_w_0()
                // Clicking the chip expands the transfer panel, which is
                // where pause / cancel live. The row is a plain div (not a
                // Button) because it's built by the toolbar slot framework.
                .when_some(on_click.clone(), |el, cb| {
                    el.cursor_pointer()
                        .on_click(move |e, _w, cx| cb(e.position(), cx))
                })
                .child(
                    svg()
                        .path(d.icon_path)
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(rgb(d.stage_color)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(d.stage_color))
                        .child(d.stage_label),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(text_muted()))
                        .min_w_0()
                        .truncate()
                        .child(format!("{}: {}", d.kind_label, d.detail)),
                );
            chip = chip.when_some(bar, |el, bar| {
                el.child(bar).when_some(p.bytes, |el, b| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .flex_shrink_0()
                            .child(format_byte_ratio(b.done, b.total)),
                    )
                })
            });
            Some(chip.into_any_element())
        },
    )
}

/// Render a thin determinate progress bar when byte counts are available.
/// Returns `None` for indeterminate stages (no `bytes` field).
fn render_progress_bar(
    bytes: Option<SftpTransferBytes>,
    color: u32,
    fill_id: &'static str,
) -> Option<impl IntoElement> {
    let b = bytes?;
    let ratio = if b.total == 0 {
        0.0
    } else {
        (b.done as f64 / b.total as f64).clamp(0.0, 1.0)
    };
    let filled_w = BAR_WIDTH * ratio as f32;
    Some(
        div()
            .w(px(BAR_WIDTH))
            .h(px(BAR_HEIGHT))
            .rounded(px(2.0))
            .bg(rgb(border()))
            .flex_shrink_0()
            .child(
                div()
                    .id(fill_id)
                    .h_full()
                    .rounded(px(2.0))
                    .bg(rgb(color))
                    .with_transition(fill_id)
                    // Linear on purpose: this tracks a byte count that
                    // updates many times per second, and an eased curve
                    // would make the bar chase-and-settle on every event.
                    .transition_when(true, duration_slow(), EASE_LINEAR, move |el| {
                        el.w(px(filled_w))
                    }),
            ),
    )
}
