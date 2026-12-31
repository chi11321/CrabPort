use gpui::{prelude::FluentBuilder, *};
use gpui_animation::animation::AnimatedWrapper;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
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

// ---------------------------------------------------------------------------
// Connection type
// ---------------------------------------------------------------------------

/// Types of new connections the user can create from the command palette.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConnectionType {
    LocalTerminal,
    SSH,
    SFTP,
    Telnet,
    Serial,
}

impl ConnectionType {
    /// i18n key stem under `new_connection.` — `label` uses it directly,
    /// `description` appends `_desc`, so the two can't drift apart.
    fn key(&self) -> &'static str {
        match self {
            ConnectionType::LocalTerminal => "local_terminal",
            ConnectionType::SSH => "ssh",
            ConnectionType::SFTP => "sftp",
            ConnectionType::Telnet => "telnet",
            ConnectionType::Serial => "serial",
        }
    }

    pub fn label(&self) -> SharedString {
        let key = format!("new_connection.{}", self.key());
        t!(&key).to_string().into()
    }

    pub fn description(&self) -> SharedString {
        let key = format!("new_connection.{}_desc", self.key());
        t!(&key).to_string().into()
    }

    pub fn icon(&self) -> &'static str {
        "icons/square-terminal.svg"
    }

    pub fn all() -> [ConnectionType; 5] {
        [
            ConnectionType::LocalTerminal,
            ConnectionType::SSH,
            ConnectionType::SFTP,
            ConnectionType::Telnet,
            ConnectionType::Serial,
        ]
    }
}

// ---------------------------------------------------------------------------
// CommandView
// ---------------------------------------------------------------------------

pub struct CommandView {
    pub open: bool,
    search_state: Option<Entity<InputState>>,
    /// Deferred focus flag set by [`Self::open`] and consumed on the next
    /// render so focus locks onto the search box even when opened via a click
    /// or keybind whose input element mounts on that frame.
    pending_focus: bool,
    /// Current search query, kept in sync via an `InputEvent::Change`
    /// subscription on `search_state`. Drives the live filtering of the
    /// sessions list.
    search_query: String,
    hosts: Vec<ConnectionHost>,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_select_host: Option<Rc<dyn Fn(i64, &mut Window, &mut App) + 'static>>,
    on_new_connection: Option<Rc<dyn Fn(ConnectionType, &mut Window, &mut App) + 'static>>,
}

impl CommandView {
    pub fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self {
            open: false,
            search_state: None,
            pending_focus: false,
            search_query: String::new(),
            hosts: Vec::new(),
            on_close: None,
            on_select_host: None,
            on_new_connection: None,
        }
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        // Lazy-init search InputState + subscribe to changes for live
        // filtering of the sessions list.
        if self.search_state.is_none() {
            let entity = cx.new(|cx| {
                InputState::new(window, cx).placeholder(t!("new_connection.search").to_string())
            });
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
        // Clear any previous query and focus the search box immediately.
        self.search_query.clear();
        if let Some(ref entity) = self.search_state {
            entity.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.focus(window, cx);
            });
        }
        self.pending_focus = true;
        cx.notify();
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        self.pending_focus = false;
        cx.notify();
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn set_hosts(&mut self, hosts: Vec<ConnectionHost>) {
        self.hosts = hosts;
    }

    pub fn set_on_close(&mut self, f: impl Fn(&mut Window, &mut App) + 'static) {
        self.on_close = Some(Rc::new(f));
    }

    pub fn set_on_select_host(&mut self, f: impl Fn(i64, &mut Window, &mut App) + 'static) {
        self.on_select_host = Some(Rc::new(f));
    }

    pub fn set_on_new_connection(
        &mut self,
        f: impl Fn(ConnectionType, &mut Window, &mut App) + 'static,
    ) {
        self.on_new_connection = Some(Rc::new(f));
    }
}

impl Render for CommandView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_open = self.open;
        // Skip building the full overlay, dialog, and animated host rows when
        // the command palette is closed and its exit transition has finished.
        let presence = Presence::new(
            ElementId::Name("command-palette-presence".into()),
            is_open,
            duration_base(),
            EASE_LINEAR,
        )
        .sample(window, cx);
        if !presence.is_mounted() {
            return div().into_any_element();
        }
        if is_open && self.pending_focus {
            self.pending_focus = false;
            if let Some(ref entity) = self.search_state {
                entity.update(cx, |state, cx| {
                    state.focus(window, cx);
                });
            }
        }
        let search = render_search_bar(self.search_state.as_ref(), is_open);
        let on_close = self.on_close.clone();
        let on_select_host = self.on_select_host.clone();
        let on_new_connection = self.on_new_connection.clone();
        let hosts = self.hosts.clone();
        let query = self.search_query.clone();

        render_overlay(is_open, on_close.clone())
            .child(render_dialog(
                is_open,
                search,
                hosts,
                query,
                on_close,
                on_select_host,
                on_new_connection,
            ))
            .into_any_element()
    }
}

// ---------------------------------------------------------------------------
// Extracted render helpers
// ---------------------------------------------------------------------------

fn render_search_bar(search_state: Option<&Entity<InputState>>, is_open: bool) -> AnyElement {
    // Only mount the live Input when the palette is open. When closed, we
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
                .child(t!("new_connection.search").to_string()),
        )
        .into_any_element()
}

fn render_overlay(
    is_open: bool,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
) -> AnimatedWrapper<Stateful<gpui::Div>> {
    let overlay_id = ElementId::Name("command-overlay".into());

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
    is_open: bool,
    search: AnyElement,
    hosts: Vec<ConnectionHost>,
    query: String,
    on_close: Option<Rc<dyn Fn(&mut Window, &mut App) + 'static>>,
    on_select_host: Option<Rc<dyn Fn(i64, &mut Window, &mut App) + 'static>>,
    on_new_connection: Option<Rc<dyn Fn(ConnectionType, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    let dialog_id = ElementId::Name("command-dialog".into());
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
            .on_key_down(move |event: &KeyDownEvent, w, cx| {
                if event.keystroke.key.as_str() == "escape" {
                    if let Some(ref cb) = on_close {
                        cb(w, cx);
                    }
                    cx.stop_propagation();
                }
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
            ScrollView::new("command-palette-scroll")
                .flex_1()
                .min_h_0()
                .content_style(|d| d.p_2().flex().flex_col())
                .child(render_hosts_list(hosts, query, is_open, on_select_host))
                .child(render_connection_list(is_open, on_new_connection)),
        )
}

fn render_hosts_list(
    hosts: Vec<ConnectionHost>,
    query: String,
    is_open: bool,
    on_select_host: Option<Rc<dyn Fn(i64, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    // Live-filter sessions by the current search query. Case-insensitive
    // match on name / host / username. Empty query shows all (capped at 5
    // for the palette).
    let q = query.trim().to_lowercase();
    let filtered: Vec<ConnectionHost> = if q.is_empty() {
        hosts.into_iter().take(5).collect()
    } else {
        hosts
            .into_iter()
            .filter(|h| {
                h.name.to_lowercase().contains(&q)
                    || h.host.to_lowercase().contains(&q)
                    || h.username.to_lowercase().contains(&q)
            })
            .collect()
    };

    div().when(!filtered.is_empty(), |el| {
        el.child(group_label(t!("sidebar.sessions")))
            .children(filtered.into_iter().map(|host| {
                let on_select = on_select_host.clone();
                let host_id = host.id;
                let is_favorite = host.favorite;
                let os_icon = host.os_id.as_deref().and_then(crate::icons::os_icon);
                command_item(
                    ElementId::Name(format!("cmd-host-{host_id}").into()),
                    "icons/server.svg",
                    os_icon,
                    host.name.clone(),
                    Some(format!("{}@{}:{}", host.username, host.host, host.port)),
                    is_open,
                    is_favorite,
                    move |w, cx| {
                        if let Some(ref cb) = on_select {
                            cb(host_id, w, cx);
                        }
                    },
                )
            }))
            .child(div().h_px().bg(rgb(command_border())).mx_1().my_1())
    })
}

fn render_connection_list(
    is_open: bool,
    on_new_connection: Option<Rc<dyn Fn(ConnectionType, &mut Window, &mut App) + 'static>>,
) -> impl IntoElement {
    div()
        .child(group_label(t!("new_connection.title")))
        .children(ConnectionType::all().into_iter().map(|ct| {
            let on_new = on_new_connection.clone();
            command_item(
                ElementId::Name(format!("cmd-conn-{ct:?}").into()),
                ct.icon(),
                None,
                ct.label(),
                Some(ct.description()),
                is_open,
                false,
                move |w, cx| {
                    gpui_animation::preset::pop::clear_pop_origin("conn-form-dialog");
                    if let Some(ref cb) = on_new {
                        cb(ct, w, cx);
                    }
                },
            )
        }))
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn command_item(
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
