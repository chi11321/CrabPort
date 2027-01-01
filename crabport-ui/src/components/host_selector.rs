//! Host selector overlay for the SFTP tab's local and remote panels.
//!
//! Renders a command-palette-style overlay listing "Local" at the top
//! followed by all saved SSH hosts (favorites first, then by
//! `last_login` descending). Clicking an item invokes `on_select` with
//! `None` (Local) or `Some(host_id)`, then closes.

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::AnimatedWrapper;
use gpui_animation::animation::TransitionExt;
use gpui_component::input::InputState;
use crate::components::scroll::ScrollView;
use crabport_core::t;
use std::rc::Rc;

use crate::color::*;
use crate::components::overlay::modal_glow_shadows;
use crate::motion::{
    EASE_LINEAR, RADIUS_LG, RADIUS_SM, SPRING_POPOVER, duration_base, duration_fast,
};
use crate::views::sessions::ConnectionHost;
use crate::views::sessions::ConnectionKind;

/// Which panel opened the host selector.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
pub enum PanelSide {
    Left = 0,
    Right = 1,
}

/// Overlay shown when the user clicks the host label button at the top
/// of either SFTP panel. Mirrors the command palette's visual style
/// but only lists "Local" + saved SSH hosts.
pub struct HostSelectorOverlay {
    pub open: bool,
    /// When `false` (default, for SFTP), only SSH hosts are listed.
    /// When `true` (terminal split-connect), SSH / Telnet / Serial hosts are
    /// all shown alongside Local Terminal.
    allow_all_kinds: bool,
    /// Prefix for element / transition IDs so multiple overlays (e.g. SFTP
    /// host selector vs. terminal split-connect host selector) never collide.
    id_prefix: &'static str,
    search_state: Option<Entity<InputState>>,
    /// Current search query, kept in sync via an `InputEvent::Change`
    /// subscription on `search_state`.
    search_query: String,
    hosts: Vec<ConnectionHost>,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    /// `None` = Local, `Some(host_id)` = remote host.
    on_select: Option<Rc<dyn Fn(Option<i64>, &mut Window, &mut App) + 'static>>,
}

impl HostSelectorOverlay {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            open: false,
            allow_all_kinds: false,
            id_prefix: "host-selector",
            search_state: None,
            search_query: String::new(),
            hosts: Vec::new(),
            on_close: None,
            on_select: None,
        }
    }

    pub fn allow_all_kinds(mut self, allow: bool) -> Self {
        self.allow_all_kinds = allow;
        self
    }

    pub fn id_prefix(mut self, prefix: &'static str) -> Self {
        self.id_prefix = prefix;
        self
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        // Lazy-init search InputState + subscribe to changes for live
        // filtering.
        if self.search_state.is_none() {
            let entity = cx.new(|cx| InputState::new(window, cx));
            cx.subscribe(
                &entity,
                |this, input, event: &gpui_component::input::InputEvent, cx| {
                    if let gpui_component::input::InputEvent::Change { .. } = event {
                        this.search_query = input.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            )
            .detach();
            self.search_state = Some(entity);
        }
        // Clear any previous query when re-opening.
        self.search_query.clear();
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        cx.notify();
    }

    pub fn set_hosts(&mut self, hosts: Vec<ConnectionHost>) {
        self.hosts = hosts;
    }

    pub fn set_on_close(&mut self, f: impl Fn(&mut Window, &mut App) + 'static) {
        self.on_close = Some(Rc::new(f));
    }

    pub fn set_on_select(&mut self, f: impl Fn(Option<i64>, &mut Window, &mut App) + 'static) {
        self.on_select = Some(Rc::new(f));
    }
}

impl Render for HostSelectorOverlay {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.open;
        let search = render_search_bar(self.search_state.as_ref(), is_open);
        let on_close = self.on_close.clone();
        let on_select = self.on_select.clone();
        let hosts = self.hosts.clone();
        let query = self.search_query.clone();
        let allow_all_kinds = self.allow_all_kinds;
        let id_prefix = self.id_prefix;

        render_overlay(id_prefix, is_open, on_close).child(render_dialog(
            id_prefix,
            is_open,
            allow_all_kinds,
            search,
            hosts,
            query,
            on_select,
        ))
    }
}

// ---------------------------------------------------------------------------
// Extracted render helpers
// ---------------------------------------------------------------------------

fn render_search_bar(search_state: Option<&Entity<InputState>>, is_open: bool) -> AnyElement {
    // Only mount the live Input when the overlay is open. When closed,
    // render the placeholder shell instead — otherwise the Input's
    // focus_handle stays live in the (opacity-0) dialog and the cursor
    // keeps blinking / receiving keystrokes through the hidden layer.
    if is_open {
        if let Some(state) = search_state {
            crate::clipboard::attach_input_paste(
                gpui_component::input::Input::new(state)
                    .prefix(
                        svg()
                            .path("icons/search.svg")
                            .size_4()
                            .text_color(rgb(text_muted())),
                    )
                    .appearance(false)
                    .bordered(false),
                state.clone(),
                crate::clipboard::PasteContext::SingleLineInput,
                None,
            )
            .into_any_element()
        } else {
            placeholder_search_bar()
        }
    } else {
        placeholder_search_bar()
    }
}

fn placeholder_search_bar() -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h_8()
        .child(
            svg()
                .path("icons/search.svg")
                .size_4()
                .text_color(rgb(text_muted())),
        )
        .child(
            div()
                .flex_1()
                .text_sm()
                .text_color(rgb(text_muted()))
                .child(t!("sftp_tab.select_host").to_string()),
        )
        .into_any_element()
}

fn render_overlay(
    id_prefix: &'static str,
    is_open: bool,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
) -> AnimatedWrapper<Stateful<gpui::Div>> {
    let overlay_id = ElementId::Name(format!("{id_prefix}-overlay").into());

    div()
        .id(overlay_id.clone())
        .absolute()
        .size_full()
        .top_0()
        .left_0()
        .flex()
        .items_start()
        .justify_center()
        .pt_16()
        .bg(rgba(0x00000000))
        .when(is_open, |el| {
            el.occlude().on_click(move |_e, w, cx| {
                if let Some(ref cb) = on_close {
                    cb(w, cx);
                }
            })
        })
        .with_transition(overlay_id)
        .transition_when_else(
            is_open,
            duration_base(),
            EASE_LINEAR,
            |el| el.bg(rgba(command_overlay())),
            |el| el.bg(rgba(0x00000000)),
        )
}

fn render_dialog(
    id_prefix: &'static str,
    is_open: bool,
    allow_all_kinds: bool,
    search: AnyElement,
    hosts: Vec<ConnectionHost>,
    query: String,
    on_select: Option<Rc<dyn Fn(Option<i64>, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    let dialog_id = ElementId::Name(format!("{id_prefix}-dialog").into());
    let open_shadows = modal_glow_shadows(input_border_focused());

    div()
        .id(dialog_id.clone())
        .relative()
        .w(px(520.0))
        .max_h(px(420.0))
        .bg(rgb(command_bg()))
        .border_1()
        .border_color(rgb(input_border_hover()))
        .rounded(RADIUS_LG)
        .flex()
        .flex_col()
        .overflow_hidden()
        .opacity(0.0)
        .top(px(-8.0))
        .when(is_open, |el| {
            el.on_click(|_, _, cx| {
                cx.stop_propagation();
            })
        })
        .with_transition(dialog_id)
        .transition_when_else(
            is_open,
            duration_base(),
            SPRING_POPOVER,
            move |el| {
                el.opacity(1.0)
                    .translate_y(px(0.0))
                    .shadow(open_shadows)
            },
            |el| el.opacity(0.0).translate_y(px(-8.0)).shadow(vec![]),
        )
        // --- Search bar ---
        .child(
            div()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(rgb(command_border()))
                .child(search),
        )
        // --- Scrollable item list ---
        .child(
            ScrollView::new(ElementId::Name(format!("{id_prefix}-scroll").into()))
                .flex_1()
                .min_h_0()
                .content_style(|d| d.p_2().flex().flex_col())
                .child(render_items_list(
                    id_prefix,
                    hosts,
                    query,
                    is_open,
                    allow_all_kinds,
                    on_select,
                )),
        )
}

fn render_items_list(
    id_prefix: &'static str,
    hosts: Vec<ConnectionHost>,
    query: String,
    is_open: bool,
    allow_all_kinds: bool,
    on_select: Option<Rc<dyn Fn(Option<i64>, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    // Live-filter hosts by the current search query. Case-insensitive
    // match on name / host / username. Empty query shows all.
    let q = query.trim().to_lowercase();
    let filtered: Vec<ConnectionHost> = hosts
        .into_iter()
        .filter(|h| allow_all_kinds || h.kind == ConnectionKind::SSH)
        .filter(|h| {
            if q.is_empty() {
                true
            } else {
                h.name.to_lowercase().contains(&q)
                    || h.host.to_lowercase().contains(&q)
                    || h.username.to_lowercase().contains(&q)
            }
        })
        .collect();

    let local_on_select = on_select.clone();
    let local_id = ElementId::Name(format!("{id_prefix}-local").into());
    let local_icon = if allow_all_kinds {
        "icons/square-terminal.svg"
    } else {
        "icons/folder.svg"
    };
    let local_label = if allow_all_kinds {
        t!("sidebar.local_terminal").to_string()
    } else {
        t!("sftp_tab.local_entry").to_string()
    };
    let local_desc = if allow_all_kinds {
        None
    } else {
        Some(t!("sftp_tab.local_entry_desc").to_string())
    };

    div()
        // --- Local entry (always at top) ---
        .child(group_label(t!("sftp_tab.select_host")))
        .child(host_item(
            local_id,
            local_icon,
            None,
            local_label,
            local_desc,
            is_open,
            false,
            move |w, cx| {
                if let Some(ref cb) = local_on_select {
                    cb(None, w, cx);
                }
            },
        ))
        .child(div().h_px().bg(rgb(command_border())).mx_1().my_1())
        // --- Saved hosts ---
        .when_else(
            !filtered.is_empty(),
            |el| {
                el.child(group_label(t!("sidebar.sessions"))).children(
                    filtered.into_iter().enumerate().map(|(i, host)| {
                        let on_select = on_select.clone();
                        let host_id = host.id;
                        let is_favorite = host.favorite;
                        let os_icon = host.os_id.as_deref().and_then(crate::icons::os_icon);
                        let desc = match host.kind {
                            ConnectionKind::Serial => host.host.clone(),
                            ConnectionKind::Telnet if host.username.is_empty() => {
                                format!("{}:{}", host.host, host.port)
                            }
                            _ => format!("{}@{}:{}", host.username, host.host, host.port),
                        };
                        host_item(
                            ElementId::Name(format!("{id_prefix}-host-{i}").into()),
                            "icons/server.svg",
                            os_icon,
                            host.name.clone(),
                            Some(desc),
                            is_open,
                            is_favorite,
                            move |w, cx| {
                                if let Some(ref cb) = on_select {
                                    cb(Some(host_id), w, cx);
                                }
                            },
                        )
                    }),
                )
            },
            |el| el,
        )
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn host_item(
    id: ElementId,
    icon_path: &'static str,
    color_icon_path: Option<&'static str>,
    label: impl Into<SharedString>,
    description: Option<impl Into<SharedString>>,
    enabled: bool,
    is_favorite: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let label = label.into();
    let desc = description.map(|d| d.into());

    let id_for_reset = id.clone();
    div()
        .id(id.clone())
        .flex()
        .items_center()
        .gap_3()
        .px_2()
        .py_2()
        .rounded(RADIUS_SM)
        .bg(rgb(command_bg()))
        .when(enabled, |el| {
            el.on_click(move |_e, w, cx| {
                gpui_animation::reset_transition(&id_for_reset);
                on_click(w, cx);
            })
        })
        .with_transition(id.clone())
        .transition_on_hover(duration_fast(), EASE_LINEAR, |hovered, el| {
            if *hovered {
                el.bg(rgb(command_item_hover()))
            } else {
                el.bg(rgb(command_bg()))
            }
        })
        .child(if let Some(path) = color_icon_path {
            crate::icons::color_icon(path, px(16.0)).into_any_element()
        } else {
            svg()
                .path(icon_path)
                .size_4()
                .text_color(rgb(text_muted()))
                .flex_shrink_0()
                .into_any_element()
        })
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(text_primary()))
                                .child(label.clone()),
                        )
                        .when(is_favorite, |el| {
                            el.child(
                                svg()
                                    .path("icons/star.svg")
                                    .size_3()
                                    .text_color(rgb(term_yellow())),
                            )
                        }),
                )
                .when_some(desc, |el, desc| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(text_muted()))
                            .mt_0p5()
                            .child(desc),
                    )
                }),
        )
}

fn group_label(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .px_2()
        .pt_3()
        .pb_1()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(command_group_label()))
        .child(text.into())
}
