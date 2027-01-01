//! "About CrabPort" window.
//!
//! Layout mirrors the main app: a narrow sidebar of tab buttons on the left
//! and a content pane on the right. Two tabs are exposed:
//!
//! - **Version** — application name + version, centered.
//! - **License** — the full Apache-2.0 LICENSE text (embedded at compile
//!   time from `LICENSE` via `include_str!`) followed by a scrollable list
//!   of third-party dependencies, generated at build time from
//!   `Cargo.lock` by `crabport-ui/build.rs` (`OUT_DIR/about_dependencies.rs`).
//!
//! Opened via [`AboutWindow::open`] or the global [`focus_or_open`] helper.

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::label::Label;
use gpui_component::{VirtualListScrollHandle, v_virtual_list};
use crabport_core::t;

use crate::app_state::AppState;
use crate::color::*;
use crate::components::button::Button;
use crate::components::scroll::ScrollbarOverlay;
use crate::components::tab_transition::TabContentTransition;
use crate::components::window_controls::{HAS_CLIENT_CONTROLS, WindowControls};
use crate::components::window_layout::{
    SidebarTabEntry, render_sidebar_window, render_tab_sidebar,
};
use crate::motion::{RADIUS_FULL, RADIUS_MD};
use crate::version_check::{UpdateController, UpdateStatus, format_download_progress};

// The project is licensed under Apache 2.0. We show the license name as
// plain text rather than embedding the full LICENSE text (200+ lines) —
// keeps the About window lean and avoids the rendering cost of a long
// text block. Anyone needing the full text can find it in the source tree.
const LICENSE_NAME: &str = "Apache License 2.0";

// In-app icons under `assets/icons/` are sourced from open-source icon sets:
// lucide (ISC), Catppuccin VSCode Icons (MIT), Lobe Icons (MIT), Simple Icons
// (CC0-1.0), and Devicon (MIT). Full license texts ship under
// `THIRD-PARTY-LICENSES/`.
const ICONS_NAME: &str =
    "lucide (ISC) · Catppuccin Icons (MIT) · Lobe Icons (MIT) · Simple Icons (CC0) · Devicon (MIT)";

// Build-time-generated dependency table. See `crabport-ui/build.rs`.
include!(concat!(env!("OUT_DIR"), "/about_dependencies.rs"));

/// Which tab is currently selected in the About window's sidebar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AboutTab {
    Version,
    License,
}

impl AboutTab {
    const ALL: [AboutTab; 2] = [AboutTab::Version, AboutTab::License];

    fn label(self) -> SharedString {
        match self {
            AboutTab::Version => t!("window.about.tab.version").into(),
            AboutTab::License => t!("window.about.tab.license").into(),
        }
    }

    fn sidebar_entries() -> Vec<SidebarTabEntry> {
        Self::ALL
            .iter()
            .enumerate()
            .map(|(i, tab)| SidebarTabEntry {
                id: ElementId::Name(format!("about-tab-{i}").into()),
                label: tab.label(),
                icon: None,
            })
            .collect()
    }
}

/// Root view for the About window.
pub struct AboutWindow {
    /// Cached app version string. Read once at construction time so renders
    /// are pure and don't re-query cargo metadata.
    version: SharedString,
    /// Active sidebar tab. Defaults to `Version` so the window opens on the
    /// most commonly-needed pane.
    tab: AboutTab,
    /// Scroll handle for the dependency list virtual list.
    deps_scroll: VirtualListScrollHandle,
    /// Global built-in update controller shared with the main window.
    updater: Entity<UpdateController>,
    /// Keeps our observation of `updater` alive for the window's lifetime.
    _updater_sub: Subscription,
}

impl AboutWindow {
    /// Open the About window (or no-op if one already exists — callers
    /// should normally go through [`crate::windows::focus_or_open`] for the
    /// singleton check).
    pub fn open(cx: &mut App) -> Task<Result<WindowHandle<gpui_component::Root>>> {
        // Slightly taller than the original single-pane About so the License
        // tab has room for a scrollable text block + dependency list.
        let options = crate::windows::aux_window_options(
            t!("window.about.title").to_string().into(),
            size(px(640.0), px(480.0)),
            size(px(520.0), px(360.0)),
            cx,
        );

        let version = env!("CARGO_PKG_VERSION").into();
        let updater = AppState::updater(cx);

        cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                let view = cx.new(|cx| {
                    let sub = cx.observe(&updater, |_, _, cx| cx.notify());
                    AboutWindow {
                        version,
                        tab: AboutTab::Version,
                        deps_scroll: VirtualListScrollHandle::new(),
                        updater,
                        _updater_sub: sub,
                    }
                });
                gpui_component::Root::new(view, window, cx)
            })
        })
    }

    fn render_version_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.updater.read(cx).status().clone();
        let updater = self.updater.clone();

        let update_card = match status {
            UpdateStatus::Idle => div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .child(
                    Button::new("about-check-update")
                        .centered(true)
                        .h_8()
                        .px_3()
                        .text_xs()
                        .child(t!("version_check.action.check_updates").to_string())
                        .on_click(move |_e, _w, cx| {
                            updater.update(cx, |u, cx| u.check_for_updates(false, cx));
                        }),
                )
                .into_any_element(),
            UpdateStatus::Checking => div()
                .text_xs()
                .text_color(rgb(text_muted()))
                .child(t!("version_check.status.checking").to_string())
                .into_any_element(),
            UpdateStatus::UpToDate => div()
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(term_green()))
                        .child(t!("version_check.status.up_to_date").to_string()),
                )
                .child(
                    Button::new("about-recheck-update")
                        .centered(true)
                        .h_8()
                        .px_3()
                        .text_xs()
                        .child(t!("version_check.action.check_updates").to_string())
                        .on_click(move |_e, _w, cx| {
                            updater.update(cx, |u, cx| u.check_for_updates(false, cx));
                        }),
                )
                .into_any_element(),
            UpdateStatus::Available {
                release,
                can_self_update,
            } => {
                let url = release.html_url.clone();
                let updater_install = updater.clone();
                div()
                    .w(px(340.0))
                    .p_3()
                    .rounded(RADIUS_MD)
                    .bg(rgb(surface_hover()))
                    .border_1()
                    .border_color(rgb(border()))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(text_primary()))
                            .child(
                                t!(
                                    "version_check.status.available_short",
                                    latest = release.version.as_str()
                                )
                                .to_string(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when(can_self_update, |el| {
                                el.child(
                                    Button::new("about-install-update")
                                        .primary()
                                        .centered(true)
                                        .h_8()
                                        .px_3()
                                        .text_xs()
                                        .child(
                                            t!("version_check.action.update_now").to_string(),
                                        )
                                        .on_click(move |_e, _w, cx| {
                                            updater_install
                                                .update(cx, |u, cx| u.start_install(cx));
                                        }),
                                )
                            })
                            .child(
                                Button::new("about-open-release")
                                    .centered(true)
                                    .h_8()
                                    .px_3()
                                    .text_xs()
                                    .child(
                                        if can_self_update {
                                            t!("version_check.action.release_page")
                                        } else {
                                            t!("version_check.action.manual_download")
                                        }
                                        .to_string(),
                                    )
                                    .on_click(move |_e, _w, cx| {
                                        cx.open_url(&url);
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            UpdateStatus::Benchmarking { .. } => {
                let updater_cancel = updater.clone();
                div()
                    .w(px(340.0))
                    .p_3()
                    .rounded(RADIUS_MD)
                    .bg(rgb(surface_hover()))
                    .border_1()
                    .border_color(rgb(border()))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .child(t!("version_check.status.benchmarking").to_string()),
                    )
                    .child(
                        Button::new("about-cancel-benchmark")
                            .centered(true)
                            .h_7()
                            .px_2p5()
                            .text_xs()
                            .child(t!("version_check.action.cancel").to_string())
                            .on_click(move |_e, _w, cx| {
                                updater_cancel.update(cx, |u, _| u.cancel_install());
                            }),
                    )
                    .into_any_element()
            }
            UpdateStatus::Downloading {
                mirror_name,
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                let frac = status.download_fraction();
                let progress = format_download_progress(downloaded_bytes, total_bytes);
                let label = if progress.is_empty() {
                    t!(
                        "version_check.status.downloading_mirror",
                        mirror = mirror_name
                    )
                    .to_string()
                } else {
                    t!(
                        "version_check.status.downloading_progress",
                        mirror = mirror_name,
                        progress = progress.as_str()
                    )
                    .to_string()
                };
                let bar_w = 312.0_f32;
                let fill_w = (bar_w * frac).max(6.0).min(bar_w);
                let updater_cancel = updater.clone();
                div()
                    .w(px(340.0))
                    .p_3()
                    .rounded(RADIUS_MD)
                    .bg(rgb(surface_hover()))
                    .border_1()
                    .border_color(rgb(border()))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(text_primary()))
                                    .child(label),
                            )
                            .child(
                                Button::new("about-cancel-download")
                                    .centered(true)
                                    .h_6()
                                    .px_2()
                                    .text_xs()
                                    .child(t!("version_check.action.cancel").to_string())
                                    .on_click(move |_e, _w, cx| {
                                        updater_cancel.update(cx, |u, _| u.cancel_install());
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w(px(bar_w))
                            .h(px(6.0))
                            .rounded(RADIUS_FULL)
                            .bg(rgb(bg_tab_bar()))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(fill_w))
                                    .rounded(RADIUS_FULL)
                                    .bg(rgb(term_blue())),
                            ),
                    )
                    .into_any_element()
            }
            UpdateStatus::Installing { .. } => div()
                .w(px(340.0))
                .p_3()
                .rounded(RADIUS_MD)
                .bg(rgb(surface_hover()))
                .border_1()
                .border_color(rgb(border()))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(text_muted()))
                        .child(t!("version_check.status.installing").to_string()),
                )
                .into_any_element(),
            UpdateStatus::Restarting { version } => div()
                .w(px(340.0))
                .p_3()
                .rounded(RADIUS_MD)
                .bg(rgb(surface_hover()))
                .border_1()
                .border_color(rgb(border()))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(term_green()))
                        .child(
                            t!(
                                "version_check.status.restarting",
                                version = version.as_str()
                            )
                            .to_string(),
                        ),
                )
                .into_any_element(),
            UpdateStatus::Failed {
                error,
                release,
                can_self_update,
            } => {
                let msg = if release.is_some() {
                    t!(
                        "version_check.status.install_failed",
                        error = error.as_str()
                    )
                    .to_string()
                } else {
                    t!(
                        "version_check.status.check_failed",
                        error = error.as_str()
                    )
                    .to_string()
                };
                let updater_retry = updater.clone();
                let updater_check = updater.clone();
                div()
                    .w(px(340.0))
                    .p_3()
                    .rounded(RADIUS_MD)
                    .bg(rgb(surface_hover()))
                    .border_1()
                    .border_color(rgb(border()))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(term_yellow()))
                            .whitespace_normal()
                            .child(msg),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when_else(
                                release.is_some() && can_self_update,
                                |el| {
                                    el.child(
                                        Button::new("about-retry-update")
                                            .primary()
                                            .centered(true)
                                            .h_7()
                                            .px_2p5()
                                            .text_xs()
                                            .child(t!("version_check.action.retry").to_string())
                                            .on_click(move |_e, _w, cx| {
                                                updater_retry
                                                    .update(cx, |u, cx| u.start_install(cx));
                                            }),
                                    )
                                },
                                |el| {
                                    el.child(
                                        Button::new("about-retry-check")
                                            .centered(true)
                                            .h_7()
                                            .px_2p5()
                                            .text_xs()
                                            .child(t!("version_check.action.retry").to_string())
                                            .on_click(move |_e, _w, cx| {
                                                updater_check.update(cx, |u, cx| {
                                                    u.check_for_updates(false, cx)
                                                });
                                            }),
                                    )
                                },
                            )
                            .when_some(release.as_ref().map(|r| r.html_url.clone()), |el, url| {
                                el.child(
                                    Button::new("about-manual-download")
                                        .centered(true)
                                        .h_7()
                                        .px_2p5()
                                        .text_xs()
                                        .child(
                                            t!("version_check.action.manual_download").to_string(),
                                        )
                                        .on_click(move |_e, _w, cx| {
                                            cx.open_url(&url);
                                        }),
                                )
                            }),
                    )
                    .into_any_element()
            }
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_2xl()
                    .text_color(rgb(text_primary()))
                    .child("CrabPort"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(text_muted()))
                    .child(format!("v{}", self.version)),
            )
            .child(div().pt_2().child(update_card))
    }

    fn render_license_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // License is shown as a single static line (the license name) —
        // no need to embed the full Apache-2.0 text. The dependency list
        // below uses `v_virtual_list` so only visible rows are laid out.

        // --- Dependency rows ---
        let deps_count = ABOUT_DEPENDENCIES.len();
        let deps_item_sizes = Rc::new(
            (0..deps_count)
                .map(|_| Size {
                    width: px(0.0),
                    height: px(24.0),
                })
                .collect::<Vec<_>>(),
        );
        let deps_scroll = self.deps_scroll.clone();
        let deps_list = v_virtual_list(
            cx.entity(),
            "about-deps-list",
            deps_item_sizes,
            move |_this, range, _window, _cx| {
                range
                    .map(|i| {
                        let (name, ver) = ABOUT_DEPENDENCIES[i];
                        div()
                            .id(ElementId::Name(format!("about-dep-{}", i).into()))
                            .h(px(24.0))
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_3()
                            .text_xs()
                            .text_color(rgb(text_primary()))
                            .child(Label::new(name.to_string()))
                            .child(
                                div()
                                    .text_color(rgb(text_muted()))
                                    .child(Label::new(ver.to_string())),
                            )
                    })
                    .collect::<Vec<_>>()
            },
        )
        .track_scroll(&deps_scroll);

        div()
            .size_full()
            .flex()
            .flex_col()
            .p_4()
            .gap_3()
            .overflow_hidden()
            // --- License block ---
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(text_primary()))
                            .child(t!("window.about.license").to_string()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(text_muted()))
                            .child(LICENSE_NAME),
                    ),
            )
            // --- Icons attribution block ---
            // All SVG icons bundled with CrabPort are from the lucide icon
            // set (https://lucide.dev), licensed under the ISC License.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(text_primary()))
                            .child(t!("window.about.icons").to_string()),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(text_muted()))
                            .child(ICONS_NAME),
                    ),
            )
            // --- Dependencies block ---
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(text_primary()))
                    .child(t!("window.about.dependencies").to_string()),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .border_1()
                    .border_color(rgb(border()))
                    .bg(rgb(bg_tab_bar()))
                    .rounded(RADIUS_MD)
                    .overflow_hidden()
                    .child(deps_list)
                    .child(ScrollbarOverlay::vertical(
                        "about-deps-scrollbar",
                        deps_scroll.clone(),
                    )),
            )
    }
}

impl Render for AboutWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let handle = cx.entity().clone();
        let selected_idx = AboutTab::ALL
            .iter()
            .position(|t| *t == self.tab)
            .unwrap_or(0);

        let content: AnyElement = match self.tab {
            AboutTab::Version => self.render_version_pane(cx).into_any_element(),
            AboutTab::License => self.render_license_pane(cx).into_any_element(),
        };

        // The content pane is overlapped at the top by the `h_11` (44px)
        // client-side window controls strip on Windows/Linux. Push content
        // down by that height so the first row of text/controls isn't
        // hidden under the buttons. macOS uses the native title bar and
        // renders no overlap, so no padding is added there.
        let content = if HAS_CLIENT_CONTROLS {
            div().pt_6().h_full().child(content).into_any_element()
        } else {
            content
        };
        let content = TabContentTransition::vertical(
            "about-tab-content",
            selected_idx as u64,
            selected_idx,
            content,
        );

        render_sidebar_window(
            render_tab_sidebar(
                AboutTab::sidebar_entries(),
                px(160.0),
                selected_idx,
                move |idx, _w, cx| {
                    handle.update(cx, |view, cx| {
                        view.tab = AboutTab::ALL[idx];
                        cx.notify();
                    });
                },
            ),
            content,
        )
        .when(HAS_CLIENT_CONTROLS, |el| {
            el.child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_11()
                    .flex()
                    .items_center()
                    .pr_2()
                    .child(WindowControls::new("about")),
            )
        })
    }
}
