use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_animation::animation::TransitionExt;
use gpui_animation::presence::Presence;
use gpui_animation::transition::Transition;
use rust_i18n::t;

use crate::app::AppCtx;
use crate::app::{CrabportApp, SidebarItem, Tab, TabKind};
use crate::color::*;
use crate::components::dialog::{AlertSeverity, AlertState};
use crate::layouts::panel::{render_panel, render_panel_divider, render_panel_drag_canvas};
use crate::motion::{
    EASE_FLUID, EASE_STANDARD, RADIUS_MD, RADIUS_SM, SPRING_TACTILE, duration_fast,
    duration_moderate, speed_multiplier,
};
use crate::views::panel::{MountedPanel, PanelKind};
use crate::views::panel::ai::AiPanel;
use crate::views::panel::sftp::SftpDragValue;
use crate::views::sessions::{ConnectionFormState, ConnectionHost};
use crate::views::terminal::TerminalView;
use crate::views::terminal::split::{SplitDir, SplitNode};
use crate::views::terminal::toolbar::{TerminalToolbarInput, render_terminal_toolbar};
use crabport_terminal::terminal::{RemoteMetrics, RemoteStatus, SftpTransferKind};

/// Clone the active terminal's `Entity` so a callback can forward calls to
/// the backend without capturing a borrow on `terminal_views`.
fn terminal_entity(
    is_terminal: bool,
    active_tab: Option<&Tab>,
    terminal_views: &HashMap<u64, Entity<TerminalView>>,
) -> Option<Entity<TerminalView>> {
    if !is_terminal {
        return None;
    }
    active_tab
        .and_then(|tab| terminal_views.get(&tab.id))
        .cloned()
}

/// Wrap an app-method call into the `Rc<dyn Fn(&mut Window, &mut App)>`
/// callback shape the sidebar views take.
fn app_cb0(
    handle: &Entity<CrabportApp>,
    f: impl Fn(&mut CrabportApp, &mut Window, &mut Context<CrabportApp>) + 'static,
) -> Rc<dyn Fn(&mut Window, &mut App)> {
    let handle = handle.clone();
    Rc::new(move |w, cx| {
        handle.update(cx, |app, cx| f(app, w, cx));
    })
}

/// Like [`app_cb0`] but for callbacks that receive an item id.
fn app_cb1(
    handle: &Entity<CrabportApp>,
    f: impl Fn(&mut CrabportApp, i64, &mut Window, &mut Context<CrabportApp>) + 'static,
) -> Rc<dyn Fn(i64, &mut Window, &mut App)> {
    let handle = handle.clone();
    Rc::new(move |id, w, cx| {
        handle.update(cx, |app, cx| f(app, id, w, cx));
    })
}

/// Build an optional panel callback that forwards to a method on the
/// active terminal view: `term_cb!(term, (arg: Ty, ...), view => expr)`
/// expands to `term.clone().map(|entity| Rc::new(move |arg..., cx| {
/// entity.read_with(cx, |view, _cx| expr) }))` with the matching
/// `Rc<dyn Fn(..., &mut App)>` coercion. `None` when there is no active
/// terminal (the panels render disabled).
macro_rules! term_cb {
    ($term:expr, ($($arg:ident : $ty:ty),*), $view:ident => $body:expr) => {
        $term.clone().map(|entity| {
            Rc::new(move |$($arg: $ty,)* cx: &mut App| {
                entity.read_with(cx, |$view, _cx| {
                    $body;
                });
            }) as Rc<dyn Fn($($ty,)* &mut App)>
        })
    };
}

pub fn render_content(
    selected: SidebarItem,
    handle: &Entity<CrabportApp>,
    tabs: &[Tab],
    active_tab_id: u64,
    terminal_views: &HashMap<u64, Entity<TerminalView>>,
    split_trees: &HashMap<u64, crate::views::terminal::split::SplitTree>,
    pane_views: &HashMap<u64, Entity<TerminalView>>,
    sftp_view: &Entity<crate::views::sftp::SftpTabView>,
    hosts: &[ConnectionHost],
    form_entity: Option<&ConnectionFormState>,
    // Active panel pane the user last selected (semantic identity, not a
    // positional index — see `PanelKind`). Read by the caller (which owns
    // the `CrabportApp` borrow) and passed in to avoid a nested
    // `handle.read_with` during render.
    panel_active_tab: PanelKind,
    // Whether the user has toggled the right-hand panel open for this tab.
    // The toolbar's panel toggle button flips this; `render_panel`'s
    // `with_transition` drives the slide animation. The caller (which owns
    // the `CrabportApp` borrow) pre-reads it to avoid a nested
    // `handle.read_with` during render.
    panel_open: bool,
    // Pre-read by the caller (which owns the `CrabportApp` borrow) to avoid
    // a nested `handle.read_with` during render — same reason as
    // `panel_active_tab`.
    tunnel_list: Vec<crate::views::tunnels::TunnelView>,
    tunnel_form_state: Option<crate::views::tunnels::TunnelFormState>,
    snippet_form_state: Option<crate::views::snippets::SnippetFormState>,
    // Current panel width in px (either the live drag value or the persisted
    // config value). Drives the panel's rendered width.
    panel_width: f32,
    // Whether a panel resize drag is in progress.
    panel_dragging: bool,
    // The active terminal pane's AI assistant panel, if that pane has one.
    // One panel exists per terminal session (see `CrabportApp::ai_panels`),
    // so switching panes switches the conversation with it; `None` on tabs
    // without a terminal (the Home page).
    ai_panel: Option<&Entity<AiPanel>>,
    ctx: &AppCtx,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    // Unpack the shared context once — every field is a cheap handle/Arc.
    let sftp_panel = &ctx.sftp_panel;
    let ai_panel = ai_panel.cloned();
    let snippets_panel = &ctx.snippets_panel;
    let history_panel = &ctx.history_panel;
    let tunnels_panel = &ctx.tunnels_panel;
    let sessions_view = &ctx.sessions_view;
    let snippets_view = &ctx.snippets_view;
    let tunnels_view = &ctx.tunnels_view;
    let context_menu = &ctx.context_menu;
    let alert_controller = &ctx.alert;
    let active_tab = tabs.iter().find(|t| t.id == active_tab_id);
    // Filter the tunnel list for the panel down to only the tunnels that
    // belong to the active terminal's host. A local PTY tab (`host_id` =
    // `None`) has no host → empty list; an SSH/Telnet tab shows only its own
    // host's tunnels. The full-page TunnelsView (SidebarItem::Tunnels arm
    // below) consumes the original unfiltered `tunnel_list`.
    let active_host_id = active_tab
        .and_then(|tab| terminal_views.get(&tab.id))
        .and_then(|entity| entity.read_with(cx, |view, _cx| view.host_id()));
    let tunnel_list_for_panel: Vec<crate::views::tunnels::TunnelView> = tunnel_list
        .iter()
        .filter(|t| Some(t.host_id) == active_host_id)
        .cloned()
        .collect();

    let view: AnyElement = match active_tab.map(|t| t.kind) {
        Some(TabKind::Home) => {
            match selected {
                SidebarItem::Sessions => {
                    sessions_view.update(cx, |view, cx| {
                        view.set_state(
                            hosts.to_vec(),
                            form_entity.cloned(),
                            Some(app_cb0(handle, |app, w, cx| {
                                app.open_connection_form(w, cx)
                            })),
                            Some(app_cb0(handle, |app, window, cx| {
                                app.open_ssh_import(window, cx)
                            })),
                            Some(app_cb1(handle, |app, id, _w, cx| {
                                app.connect_to_host(id, cx)
                            })),
                            Some(app_cb1(handle, |app, id, w, cx| {
                                app.switch_sftp_panel_host(id, w, cx)
                            })),
                            Some(app_cb1(handle, |app, id, w, cx| app.edit_host(id, w, cx))),
                            Some(app_cb1(handle, |app, id, w, cx| app.clone_host(id, w, cx))),
                            Some(app_cb1(handle, |app, id, _w, cx| app.remove_host(id, cx))),
                            context_menu.clone(),
                            alert_controller.clone(),
                            cx,
                        );
                    });

                    sessions_view.clone().into_any_element()
                }
                SidebarItem::Tunnels => {
                    tunnels_view.update(cx, |view, cx| {
                        view.set_state(
                            tunnel_list,
                            hosts.to_vec(),
                            Some(app_cb0(handle, |app, w, cx| {
                                app.open_tunnel_form_for_create(w, cx)
                            })),
                            Some(app_cb1(handle, |app, id, w, cx| {
                                app.start_tunnel_owned(id, w, cx)
                            })),
                            Some(app_cb1(handle, |app, id, _w, cx| app.stop_tunnel(id, cx))),
                            Some(app_cb1(handle, |app, id, w, cx| {
                                app.open_tunnel_form_for_edit(id, w, cx)
                            })),
                            Some(app_cb1(handle, |app, id, _w, cx| app.remove_tunnel(id, cx))),
                            context_menu.clone(),
                            alert_controller.clone(),
                            tunnel_form_state,
                            cx,
                        );
                    });

                    tunnels_view.clone().into_any_element()
                }
                SidebarItem::Snippets => {
                    // Read snippets from the shared `AppState` cache so renders
                    // never hit SQLite on every frame.
                    let rows: Vec<crate::views::snippets::SnippetRow> =
                        crate::app_state::AppState::snippets(cx)
                            .iter()
                            .map(|s| crate::views::snippets::SnippetRow {
                                id: s.id,
                                name: s.name.clone(),
                                command: s.command.clone(),
                                favorite: s.favorite,
                                group_id: s.group_id,
                            })
                            .collect();
                    snippets_view.update(cx, |view, cx| {
                        view.set_state(
                            rows,
                            context_menu.clone(),
                            alert_controller.clone(),
                            Some(app_cb0(handle, |app, w, cx| {
                                app.open_snippet_form_for_create(w, cx)
                            })),
                            Some(app_cb1(handle, |app, id, w, cx| {
                                app.open_snippet_form_for_edit(id, w, cx)
                            })),
                            snippet_form_state,
                            cx,
                        );
                    });
                    snippets_view.clone().into_any_element()
                }
                SidebarItem::History => {
                    // Push the shared overlay hosts into the view before
                    // render (mirrors the Snippets / Tunnels arms).
                    let history_view = &ctx.history_view;
                    history_view.update(cx, |view, cx| {
                        view.set_state(context_menu.clone(), alert_controller.clone(), cx);
                    });
                    history_view.clone().into_any_element()
                }
            }
        }
        Some(TabKind::Terminal) => {
            if let Some(tab) = active_tab {
                let tab_id = tab.id;
                // Clone the terminal entity so the on_drop handler can
                // Read the active terminal view's search state first so both
                // the floating search bar and the multi-pane hover pill know
                // whether search is open at the top-right corner.
                let term_view = terminal_views.get(&tab_id).cloned();
                let (search_visible, search_state, search_active, search_total) = match &term_view {
                    Some(entity) => entity.read_with(cx, |view, _cx| {
                        (
                            view.search_visible(),
                            view.search_state().cloned(),
                            view.search_active(),
                            view.search_match_count(),
                        )
                    }),
                    None => (false, None, None, 0),
                };
                // trigger a download when the user drags an SFTP file row
                // onto the terminal area.
                let term_entity_for_drop = terminal_views.get(&tab_id).cloned();
                // If this tab has a split tree, render the panes recursively;
                // otherwise fall back to the single terminal view.
                let inner: AnyElement = if let Some(tree) = split_trees.get(&tab_id) {
                    let multi_pane = tree.root.pane_ids().len() > 1;
                    render_split_node(
                        &tree.root,
                        tree.active_pane,
                        multi_pane,
                        search_visible,
                        &tree.enter_dirs,
                        tab_id,
                        pane_views,
                        &ctx.tooltip,
                        handle,
                    )
                    .into_any_element()
                } else if let Some(terminal_entity) = terminal_views.get(&tab_id) {
                    div()
                        .size_full()
                        .key_context("Terminal")
                        .child(terminal_entity.clone())
                        .into_any_element()
                } else {
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().text_color(rgb(text_muted())).child("Terminal"))
                        .into_any_element()
                };
                // Clone the download callback + terminal entity so the
                // on_drop handler can trigger a download when the user
                // drags an SFTP file row onto the terminal area.
                let transfers_for_drop = ctx.transfers.clone();
                let on_download_for_drop = term_entity_for_drop.clone().map(|entity| {
                    move |drag: &SftpDragValue, cx: &mut App| {
                        let remote_path = drag.remote_path.clone();
                        let name = drag.name.clone();
                        let transfers = transfers_for_drop.clone();
                        let rx = cx.prompt_for_paths(PathPromptOptions {
                            files: false,
                            directories: true,
                            multiple: false,
                            prompt: Some(t!("sftp.download_prompt").to_string().into()),
                        });
                        let entity = entity.clone();
                        cx.spawn(async move |cx| {
                            let picked = match rx.await {
                                Ok(Ok(Some(mut paths))) => paths.pop(),
                                _ => None,
                            };
                            let Some(dest_dir) = picked else { return };
                            let local_path = dest_dir.join(&name).to_string_lossy().into_owned();
                            let _ = cx.update(|cx| {
                                // Same job registration as the SFTP panel's
                                // download callback, so a dropped file is
                                // pause/cancel-able from the transfer panel.
                                let control = crabport_sftp::TransferControl::new();
                                let label = crate::views::sftp::transfer_label(&remote_path);
                                let job_control = control.clone();
                                let _ = transfers.update(cx, |center, cx| {
                                    center.start_job(
                                        SftpTransferKind::Download,
                                        label,
                                        job_control,
                                        cx,
                                    );
                                });
                                entity.read_with(cx, |view, _cx| {
                                    view.sftp_download_controlled(
                                        &remote_path,
                                        &local_path,
                                        control,
                                    );
                                });
                            });
                        })
                        .detach();
                    }
                });
                div()
                    .size_full()
                    .relative()
                    .key_context("Terminal")
                    .child(inner)
                    .when_some(on_download_for_drop, |el, on_drop_cb| {
                        el.on_drop::<SftpDragValue>(move |drag, _w, cx| {
                            on_drop_cb(drag, cx);
                        })
                    })
                    .when_some(search_state, |el, state| {
                        let handle = handle.clone();
                        el.child(
                            div()
                                .absolute()
                                .top_2()
                                .right_2()
                                .flex()
                                .flex_col()
                                .items_end()
                                .occlude()
                                .child(crate::views::terminal::search::render_search_bar(
                                    &state,
                                    search_visible,
                                    search_active,
                                    search_total,
                                    {
                                        let handle = handle.clone();
                                        move |dir, _w, cx| {
                                            handle.update(cx, |app, cx| {
                                                if let Some(view) = app.terminal_views.get(&tab_id) {
                                                    view.update(cx, |v, cx| {
                                                        v.advance_match(*dir, cx);
                                                    });
                                                }
                                            });
                                        }
                                    },
                                    {
                                        let handle = handle.clone();
                                        move |_w, cx| {
                                            handle.update(cx, |app, cx| {
                                                if let Some(view) = app.terminal_views.get(&tab_id) {
                                                    view.update(cx, |v, cx| {
                                                        v.close_search(_w, cx);
                                                    });
                                                }
                                            });
                                        }
                                    },
                                )),
                        )
                    })
                    .into_any_element()
            } else {
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().text_color(rgb(text_muted())).child("Terminal"))
                    .into_any_element()
            }
        }
        Some(TabKind::Sftp) => {
            // Full-screen dual-panel SFTP file browser tab.
            //
            // The SftpTabView owns its own TerminalView entities (one per
            // remote panel). Host switching happens in-place — no new tabs.
            sftp_view.update(cx, |view, cx| {
                view.set_state(
                    context_menu.clone(),
                    alert_controller.clone(),
                    ctx.tooltip.clone(),
                    ctx.transfers.clone(),
                    hosts.to_vec(),
                    handle.clone(),
                    window,
                    cx,
                );
            });
            sftp_view.clone().into_any_element()
        }
        None => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(div().text_color(rgb(text_muted())).child("No tab"))
            .into_any_element(),
    };

    let is_terminal = active_tab
        .map(|t| t.kind == TabKind::Terminal)
        .unwrap_or(false);
    let is_sftp_tab = active_tab.map(|t| t.kind == TabKind::Sftp).unwrap_or(false);

    // Read monitor status & metrics from the active TerminalView's backend.
    // For terminal tabs this comes from `terminal_views`; SFTP tabs manage
    // their own terminal entities internally so there's no single terminal
    // entity to read here.
    let sftp_term = if is_terminal {
        terminal_entity(is_terminal, active_tab, terminal_views)
    } else {
        None
    };
    let (status, metrics, sftp_progress) = match &sftp_term {
        Some(entity) => entity.read_with(cx, |view, _cx| {
            let (status, metrics) = if let Some(m) = view.monitor() {
                (m.status(), m.metrics())
            } else {
                (RemoteStatus::Local, RemoteMetrics::default())
            };
            // Clone the live SFTP progress snapshot so the toolbar can
            // render it without holding the entity lock across the
            // render call. `None` when no transfer is in flight.
            (status, metrics, view.sftp_progress().cloned())
        }),
        None => (
            RemoteStatus::Local,
            RemoteMetrics::default(),
            // SFTP tab: read progress from whichever of the tab's two
            // panels has an active transfer. This keeps the shared
            // toolbar's animation alive across terminal ↔ SFTP switches.
            if is_sftp_tab {
                sftp_view.read_with(cx, |v, _cx| v.sftp_progress(cx))
            } else {
                None
            },
        ),
    };

    // Whether the active tab is a remote session. Used by the readiness gate
    // below to tell a remote handshake still in flight apart from a local PTY
    // whose worker thread is still starting.
    let is_remote = active_tab.map(|t| t.is_remote).unwrap_or(false);

    // Only expand the right-hand panel once the session is fully connected:
    // remote (SSH / Telnet) backends cycle through `Connecting` ->
    // `Connected` (or `Disconnected`), and expanding early would shift the
    // layout while the handshake is still in flight.
    //
    // A *local* PTY is different: it reports `RemoteStatus::Local` once its
    // backend exists, but `PendingPtyBackend` reports `Connecting` for the
    // few frames its worker thread spends building the child. Treating that
    // as "not ready" dragged an already-open panel toward `w_0` the moment a
    // new terminal tab or split appeared, then re-expanded it when the PTY
    // landed — visible as the tail of the slide-in animation replaying. Local
    // tabs are therefore considered ready even while `Connecting` (only a
    // hard `Disconnected` hides the panel).
    //
    // The user can still toggle the panel closed via the toolbar button even
    // when the session is ready — `panel_open` (defaulting to true) is
    // AND-ed with the readiness check so the panel never appears mid-connect.
    // For remote sessions, wait until the connection overlay starts dissolving
    // (after its brief "✓ Connected" beat) so the right panel glides open in
    // lockstep with the fade-out instead of slamming in while the overlay is
    // still opaque and jerking the centered status sideways.
    let overlay_ready = sftp_term
        .as_ref()
        .map(|entity| entity.read_with(cx, |view, _| view.is_overlay_fading_or_hidden()))
        .unwrap_or(true);
    let panel_show = is_terminal
        && panel_open
        && match status {
            RemoteStatus::Connected => overlay_ready,
            RemoteStatus::Local => true,
            RemoteStatus::Connecting => !is_remote,
            RemoteStatus::Disconnected => false,
        };

    // Read SFTP state from the active TerminalView's backend and push it
    // into the shared SftpPanel entity.
    let (sftp_entries, sftp_cwd): (
        std::sync::Arc<Vec<crabport_sftp::FileEntry>>,
        Option<std::sync::Arc<String>>,
    ) = match &sftp_term {
        Some(entity) => entity.read_with(cx, |view, _cx| {
            if view.allow_sftp() {
                (view.sftp_entries().unwrap_or_default(), view.sftp_cwd())
            } else {
                (std::sync::Arc::new(Vec::new()), None)
            }
        }),
        None => (std::sync::Arc::new(Vec::new()), None),
    };

    // ---- SFTP callbacks ----
    //
    // Each callback clones the active terminal entity and forwards a call to
    // the matching `view.sftp_*` method. The callbacks are `None` when the
    // active tab isn't a terminal or has no terminal entity.

    let sftp_navigate = term_cb!(sftp_term, (path: String), view => view.sftp_navigate(&path));
    // Downloads / uploads started from the right-hand SFTP panel register a
    // job with the global transfer center before hitting the backend, so the
    // transfer panel can show them with pause / cancel controls. (The plain
    // `sftp_download` / `sftp_upload` wrappers are used by paths that don't
    // have a center handle — e.g. the AI tools.)
    let transfers_for_sftp = ctx.transfers.clone();
    let sftp_download: Option<Rc<dyn Fn(String, String, &mut App)>> =
        sftp_term.clone().map(|entity| {
            let transfers = transfers_for_sftp.clone();
            Rc::new(
                move |remote_path: String, local_path: String, cx: &mut App| {
                    let control = crabport_sftp::TransferControl::new();
                    let label = crate::views::sftp::transfer_label(&remote_path);
                    let job_control = control.clone();
                    let _ = transfers.update(cx, |center, cx| {
                        center.start_job(SftpTransferKind::Download, label, job_control, cx);
                    });
                    entity.read_with(cx, |view, _cx| {
                        view.sftp_download_controlled(&remote_path, &local_path, control);
                    });
                },
            ) as Rc<dyn Fn(String, String, &mut App)>
        });
    let sftp_upload: Option<Rc<dyn Fn(String, String, &mut App)>> =
        sftp_term.clone().map(|entity| {
            let transfers = transfers_for_sftp.clone();
            Rc::new(
                move |local_path: String, remote_path: String, cx: &mut App| {
                    let control = crabport_sftp::TransferControl::new();
                    let label = crate::views::sftp::transfer_label(&local_path);
                    let job_control = control.clone();
                    let _ = transfers.update(cx, |center, cx| {
                        center.start_job(SftpTransferKind::Upload, label, job_control, cx);
                    });
                    entity.read_with(cx, |view, _cx| {
                        view.sftp_upload_controlled(&local_path, &remote_path, control);
                    });
                },
            ) as Rc<dyn Fn(String, String, &mut App)>
        });
    let sftp_delete =
        term_cb!(sftp_term, (remote_path: String), view => view.sftp_delete(&remote_path));
    let sftp_rename = term_cb!(sftp_term, (old_path: String, new_path: String),
        view => view.sftp_rename(&old_path, &new_path));
    let sftp_edit =
        term_cb!(sftp_term, (remote_path: String), view => view.sftp_open_in_editor(&remote_path));
    let sftp_mkdir =
        term_cb!(sftp_term, (remote_path: String), view => view.sftp_mkdir(&remote_path));

    // ---- Panel capability flags ----
    //
    // Each right-hand panel pane is shown only when the active terminal's
    // backend reports the matching capability. This replaces the old
    // `has_sftp || is_remote` gate so a Telnet tab shows History + Snippets
    // (no SFTP / Tunnels) while an SSH tab shows all four, and a local PTY
    // tab shows History + Snippets.
    // `is_remote` (declared above, next to the readiness gate) no longer gates
    // panel visibility — `cap_tunnels` (from the backend's `allow_tunnels()`)
    // is the source of truth for which panes exist.
    let (cap_sftp, cap_history, cap_snippets, cap_tunnels) = sftp_term
        .as_ref()
        .map(|entity| {
            entity.read_with(cx, |view, _cx| {
                (
                    view.allow_sftp(),
                    view.allow_history(),
                    view.allow_snippets(),
                    view.allow_tunnels(),
                )
            })
        })
        .unwrap_or((false, false, false, false));
    // AI assistant panel capability — endpoint-scoped, not backend-scoped:
    // available on any terminal tab while AI is enabled in settings. A pane
    // must exist too: panels are per terminal session, so the Home page (and
    // any tab without a terminal) has none.
    let cap_ai =
        crabport_core::config::with(|cfg| cfg.ai.enabled) && ai_panel.is_some();
    // Only push state into right-hand panel views whose capability is active
    // for the current tab; on Home / Sessions / Snippets / Tunnels / History
    // tabs all `cap_*` flags are false so zero hidden panel updates run.
    if cap_sftp {
        sftp_panel.update(cx, |panel, cx| {
            panel.set_state(
                sftp_entries,
                sftp_cwd,
                sftp_navigate,
                sftp_download,
                sftp_upload,
                sftp_delete,
                sftp_rename,
                sftp_edit,
                sftp_mkdir,
                active_tab_id,
                context_menu.clone(),
                alert_controller.clone(),
                ctx.tooltip.clone(),
                window,
                cx,
            );
        });
    }

    // ---- Tunnels panel ----
    if cap_tunnels {
        let handle_for_start = handle.clone();
        let tab_id = active_tab_id;
        let tunnels_on_start: Option<Rc<dyn Fn(i64, &mut App)>> =
            Some(Rc::new(move |tunnel_id: i64, cx: &mut App| {
                handle_for_start.update(cx, |app, cx| {
                    app.start_tunnel_borrowed(tunnel_id, tab_id, cx);
                });
            }) as Rc<dyn Fn(i64, &mut App)>);
        let handle_for_stop = handle.clone();
        let tunnels_on_stop: Option<Rc<dyn Fn(i64, &mut App)>> =
            Some(Rc::new(move |tunnel_id: i64, cx: &mut App| {
                handle_for_stop.update(cx, |app, cx| {
                    app.stop_tunnel(tunnel_id, cx);
                });
            }) as Rc<dyn Fn(i64, &mut App)>);
        tunnels_panel.update(cx, |panel, cx| {
            panel.set_state(
                tunnel_list_for_panel,
                tunnels_on_start,
                tunnels_on_stop,
                context_menu.clone(),
                active_tab_id,
                window,
                cx,
            );
        });
    }

    // ---- History-command panel ----
    if cap_history {
        let history_commands: std::sync::Arc<
            Vec<crate::views::panel::history_command_panel::HistoryCommand>,
        > = match &sftp_term {
            Some(entity) => std::sync::Arc::new(entity.read_with(cx, |view, _cx| {
                view.command_history()
                    .into_iter()
                    .map(
                        |c| crate::views::panel::history_command_panel::HistoryCommand {
                            command: c,
                            timestamp: None,
                        },
                    )
                    .collect::<Vec<_>>()
            })),
            None => std::sync::Arc::new(Vec::new()),
        };
        let history_on_paste =
            term_cb!(sftp_term, (cmd: String), view => view.write_raw(cmd.as_bytes()));
        let history_on_refresh = term_cb!(sftp_term, (), view => view.refresh_history());
        history_panel.update(cx, |panel, cx| {
            panel.set_state(
                history_commands,
                history_on_paste,
                history_on_refresh,
                ctx.notifications.clone(),
                ctx.tooltip.clone(),
                window,
                cx,
            );
        });
    }

    // ---- Snippets panel ----
    if cap_snippets {
        let snippets_on_run = term_cb!(sftp_term, (cmd: String), view => view.write_raw(format!("{}\r", cmd).as_bytes()));
        let snippets_on_paste =
            term_cb!(sftp_term, (cmd: String), view => view.write_raw(cmd.as_bytes()));
        snippets_panel.update(cx, |panel, cx| {
            panel.set_state(
                snippets_on_run,
                snippets_on_paste,
                ctx.tooltip.clone(),
                window,
                cx,
            );
        });
    }

    // ---- AI assistant panel ----
    if cap_ai
        && let Some(ai_panel) = &ai_panel
    {
        ai_panel.update(cx, |panel, cx| {
            panel.set_state(window, cx);
        });
    }

    // ---- Host-key prompt ----
    //
    // If the active terminal view has a pending host-key prompt (pushed by
    // the SSH backend's `check_server_key` via the verifier), surface it via
    // the global `AlertController`. We only trigger when the controller is
    // idle so we don't re-spawn the dialog on every render while it's
    // already showing — the overlay retains the `PendingHostKey` until the
    // user resolves it (the alert's confirm/cancel callbacks call
    // `TerminalView::resolve_pending_host_key`).
    if let Some(terminal_entity) = &sftp_term {
        let pending = terminal_entity.read_with(cx, |view, _| view.pending_host_key_info());
        if let Some(info) = pending {
            let controller_busy = alert_controller.read_with(cx, |c, _| c.is_active());
            if !controller_busy {
                let term_for_confirm = terminal_entity.clone();
                let on_confirm = Rc::new(move |_w: &mut Window, cx: &mut App| {
                    term_for_confirm.update(cx, |view, _cx| {
                        view.resolve_pending_host_key(true);
                    });
                });
                let term_for_cancel = terminal_entity.clone();
                let on_cancel = Rc::new(move |_w: &mut Window, cx: &mut App| {
                    term_for_cancel.update(cx, |view, _cx| {
                        view.resolve_pending_host_key(false);
                    });
                });
                alert_controller.update(cx, |c, cx| {
                    c.show(
                        AlertState {
                            severity: AlertSeverity::Warning,
                            title: t!("terminal.host_key_unknown").to_string().into(),
                            description: {
                                let host_port = if info.port == 22 {
                                    info.host.clone()
                                } else {
                                    format!("{}:{}", info.host, info.port)
                                };
                                Some(
                                    t!("terminal.host_key_prompt", host = host_port.as_str())
                                        .to_string()
                                        .into(),
                                )
                            },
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
                            open: true,
                            on_confirm: Some(on_confirm),
                            on_cancel: Some(on_cancel),
                        },
                        cx,
                    );
                });
            }
        }
    }

    div()
        .flex_1()
        // Without this the column's min-content width (the toolbar's slot
        // row, dominated by the progress chip's long path) is its flex floor:
        // once a chip's natural width exceeds the window, the whole column —
        // side panel included — gets pushed out to the right. Letting the
        // column shrink hands the overflow to the toolbar's own
        // `overflow_hidden` instead.
        .min_w_0()
        .h_full()
        .bg(rgb(bg_base()))
        .flex()
        .flex_col()
        .child(
            div()
                .flex_1()
                .flex()
                .flex_row()
                .overflow_hidden()
                .relative()
                .child(view)
                .when(
                    panel_show
                        && (cap_sftp || cap_history || cap_snippets || cap_tunnels || cap_ai),
                    |el| el.child(render_panel_divider(handle, panel_width)),
                )
                .child({
                    let handle_for_panel = handle.clone();
                    let mut mounted_panels: Vec<MountedPanel> = Vec::with_capacity(5);
                    if let Some(p) = MountedPanel::mount_when(sftp_panel.clone(), cap_sftp, cx) {
                        mounted_panels.push(p);
                    }
                    if let Some(p) =
                        MountedPanel::mount_when(history_panel.clone(), cap_history, cx)
                    {
                        mounted_panels.push(p);
                    }
                    if let Some(p) =
                        MountedPanel::mount_when(snippets_panel.clone(), cap_snippets, cx)
                    {
                        mounted_panels.push(p);
                    }
                    if let Some(p) =
                        MountedPanel::mount_when(tunnels_panel.clone(), cap_tunnels, cx)
                    {
                        mounted_panels.push(p);
                    }
                    if let Some(ref ai) = ai_panel
                        && let Some(p) = MountedPanel::mount_when(ai.clone(), cap_ai, cx)
                    {
                        mounted_panels.push(p);
                    }
                    render_panel(
                        panel_show,
                        panel_active_tab.as_panel_id(),
                        mounted_panels,
                        Some(std::rc::Rc::new(move |panel_id, _w, cx| {
                            if let Some(kind) = PanelKind::from_panel_id(panel_id) {
                                handle_for_panel.update(cx, |app, cx| {
                                    // Store per-tab so each terminal
                                    // connection keeps its own panel choice.
                                    app.panel_active_tab.insert(active_tab_id, kind);
                                    cx.notify();
                                });
                            }
                        })),
                        panel_width,
                        panel_dragging,
                    )
                })
                // Zero-size canvas that registers the window-level mouse
                // listeners driving the panel resize drag (must hook the
                // paint phase — see `render_panel_drag_canvas`).
                .child(render_panel_drag_canvas(handle)),
        )
        .child({
            let disk_for_popover = if is_terminal {
                metrics.disk.clone()
            } else {
                None
            };
            if ctx.disk_popover.read_with(cx, |p, _| p.is_mounted()) {
                ctx.disk_popover.update(cx, |p, cx| {
                    p.sync(active_tab_id, disk_for_popover.clone(), cx);
                });
            }
            let (disk_selected_mount, disk_popover_open) = ctx
                .disk_popover
                .read_with(cx, |p, _| (p.selected_mount(active_tab_id), p.is_open()));

            render_terminal_toolbar(
                TerminalToolbarInput::new(is_terminal, status, metrics, sftp_progress)
                    .disk_popover_state(disk_selected_mount, disk_popover_open),
                // The caller already passes `app_ctx` (which owns the context
                // menu controller) into `render_content`, so we grab it
                // directly here. Going through `handle.read_with(cx, ...)` would
                // panic — `CrabportApp` is already borrowed mutably by its own
                // `render` method, and GPUI forbids nested reads of the same
                // entity ("cannot read while it is already being updated").
                Some(ctx.context_menu.clone()),
                // Trailing right-aligned toolbar controls:
                // - SFTP tab: transfer history toggle.
                // - Terminal tabs: split-right, split-down, and side-panel toggle
                //   (moved off the terminal canvas into the bottom status bar so
                //   they never overlap shell output).
                if is_sftp_tab {
                    let transfers = ctx.transfers.clone();
                    let on = transfers.read_with(cx, |c, _| c.is_open());
                    vec![
                        crate::views::sftp::render_transfers_toggle(transfers, on)
                            .into_any_element(),
                    ]
                } else if is_terminal
                    && (terminal_views.contains_key(&active_tab_id)
                        || split_trees.contains_key(&active_tab_id))
                {
                    let handle_split_r = handle.clone();
                    let handle_split_d = handle.clone();
                    let handle_panel = handle.clone();
                    vec![
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(render_toolbar_action_button(
                                "term-split-right",
                                "icons/columns-2.svg",
                                t!("terminal.split_right").to_string(),
                                false,
                                ctx.tooltip.clone(),
                                move |_w, cx| {
                                    handle_split_r.update(cx, |app, cx| {
                                        app.split_active_pane(SplitDir::Vertical, cx);
                                    });
                                },
                            ))
                            .child(render_toolbar_action_button(
                                "term-split-down",
                                "icons/rows-2.svg",
                                t!("terminal.split_down").to_string(),
                                false,
                                ctx.tooltip.clone(),
                                move |_w, cx| {
                                    handle_split_d.update(cx, |app, cx| {
                                        app.split_active_pane(SplitDir::Horizontal, cx);
                                    });
                                },
                            ))
                            .child(
                                div()
                                    .w_px()
                                    .h(px(14.0))
                                    .mx_0p5()
                                    .bg(rgb(border())),
                            )
                            .child(render_toolbar_action_button(
                                "term-toggle-panel",
                                "icons/panel-right.svg",
                                t!("terminal.toggle_panel").to_string(),
                                panel_show,
                                ctx.tooltip.clone(),
                                move |_w, cx| {
                                    handle_panel.update(cx, |app, cx| {
                                        app.toggle_right_panel(active_tab_id, cx);
                                    });
                                },
                            ))
                            .into_any_element(),
                    ]
                } else {
                    Vec::new()
                },
                // Clicking the disk chip opens the multi-disk popover anchored
                // directly above the chip.
                Some(std::rc::Rc::new({
                    let disk_popover = ctx.disk_popover.clone();
                    let disk_snapshot = disk_for_popover;
                    move |pos: gpui::Point<gpui::Pixels>, cx: &mut App| {
                        let _ = disk_popover.update(cx, |p, cx| {
                            p.toggle(pos, active_tab_id, disk_snapshot.clone(), cx);
                        });
                    }
                })
                    as std::rc::Rc<dyn Fn(gpui::Point<gpui::Pixels>, &mut App)>),
                // Clicking the in-flight transfer chip expands the transfer
                // panel (anchored at the chip), so pause / cancel are one click
                // away from the status the user is looking at.
                Some(std::rc::Rc::new({
                    let transfers = ctx.transfers.clone();
                    move |pos: gpui::Point<gpui::Pixels>, cx: &mut App| {
                        let _ = transfers.update(cx, |c, cx| c.toggle(pos, cx));
                    }
                })
                    as std::rc::Rc<dyn Fn(gpui::Point<gpui::Pixels>, &mut App)>),
                {
                    let handle = handle.clone();
                    move |id, cx| {
                        // Toggle the slot's visibility flag in config and persist.
                        // The toolbar reads the flag on the next render, so the
                        // ctxmenu checkmark updates immediately.
                        let _ = crabport_core::config::update(|cfg| {
                            cfg.appearance.terminal.toolbar.toggle(id);
                        });
                        let _ = handle.update(cx, |_, cx| cx.notify());
                    }
                },
            )
        })
}

// ---------------------------------------------------------------------------
// Terminal split-pane rendering
// ---------------------------------------------------------------------------
//
// Renders a [`SplitNode`] tree as nested flex containers. Each split draws a
// draggable divider between its two children. Clicking a pane focuses it
// (updates the tab's active pane so the toolbar follows).

/// Recursively render a split node into a full-size element using
/// gpui-component's `ResizablePanelGroup` for drag-to-resize dividers.
#[allow(clippy::too_many_arguments)]
fn render_split_node(
    node: &SplitNode,
    active_pane: u64,
    multi_pane: bool,
    search_visible: bool,
    enter_dirs: &HashMap<u64, SplitDir>,
    tab_id: u64,
    pane_views: &HashMap<u64, Entity<TerminalView>>,
    tooltip: &Entity<crate::components::tooltip::TooltipController>,
    handle: &Entity<CrabportApp>,
) -> AnyElement {
    use gpui_component::resizable::{h_resizable, resizable_panel, v_resizable};
    match node {
        SplitNode::Pane(pane_id) => render_pane(
            *pane_id,
            active_pane,
            multi_pane,
            search_visible,
            enter_dirs.get(pane_id).copied(),
            tab_id,
            pane_views,
            tooltip,
            handle,
        )
        .into_any_element(),
        SplitNode::Split { dir, a, b, .. } => {
            let dir = *dir;
            let group_id =
                ElementId::Name(format!("split-group-{}-{}", tab_id, leaf_pane_id(node)).into());
            let axis = match dir {
                SplitDir::Vertical => gpui::Axis::Horizontal,
                SplitDir::Horizontal => gpui::Axis::Vertical,
            };
            // Render children. For a nested split child, wrap it in a
            // `resizable_panel` so the inner group fills its allocated space.
            let child_a = render_split_child(
                a,
                active_pane,
                multi_pane,
                search_visible,
                enter_dirs,
                tab_id,
                pane_views,
                tooltip,
                handle,
            );
            let child_b = render_split_child(
                b,
                active_pane,
                multi_pane,
                search_visible,
                enter_dirs,
                tab_id,
                pane_views,
                tooltip,
                handle,
            );

            let group = if axis == gpui::Axis::Horizontal {
                h_resizable(group_id)
            } else {
                v_resizable(group_id)
            };
            group
                .child(resizable_panel().child(child_a))
                .child(resizable_panel().child(child_b))
                .into_any_element()
        }
    }
}

/// Render a split child — either a leaf pane or a nested group (wrapped
/// in a `resizable_panel` by the caller's group).
#[allow(clippy::too_many_arguments)]
fn render_split_child(
    node: &SplitNode,
    active_pane: u64,
    multi_pane: bool,
    search_visible: bool,
    enter_dirs: &HashMap<u64, SplitDir>,
    tab_id: u64,
    pane_views: &HashMap<u64, Entity<TerminalView>>,
    tooltip: &Entity<crate::components::tooltip::TooltipController>,
    handle: &Entity<CrabportApp>,
) -> AnyElement {
    match node {
        SplitNode::Pane(pane_id) => render_pane(
            *pane_id,
            active_pane,
            multi_pane,
            search_visible,
            enter_dirs.get(pane_id).copied(),
            tab_id,
            pane_views,
            tooltip,
            handle,
        )
        .into_any_element(),
        SplitNode::Split { .. } => {
            // Nested split: render as a group, which itself becomes the child.
            render_split_node(
                node,
                active_pane,
                multi_pane,
                search_visible,
                enter_dirs,
                tab_id,
                pane_views,
                tooltip,
                handle,
            )
        }
    }
}

struct PaneEnterState {
    started_at: Instant,
    finished: bool,
}

/// One-shot visual enter transition for newly created split panes: translates
/// content by 16px along the split axis and fades opacity 0 → 1 without
/// changing layout bounds (zero extra PTY `SIGWINCH` resizes).
#[derive(IntoElement)]
struct PaneEnterTransition {
    id: ElementId,
    enter_dir: Option<SplitDir>,
    child: AnyElement,
}

impl RenderOnce for PaneEnterTransition {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(dir) = self.enter_dir else {
            return self.child;
        };
        let state = window.use_keyed_state(self.id, cx, |_, _| PaneEnterState {
            started_at: Instant::now(),
            finished: false,
        });
        if state.read(cx).finished {
            return self.child;
        }
        let (finished, started_at) = state.update(cx, |s, _| {
            if SPRING_TACTILE.is_finished(s.started_at, Duration::ZERO) {
                s.finished = true;
            }
            (s.finished, s.started_at)
        });
        if finished {
            return self.child;
        }

        window.request_animation_frame();
        let raw = SPRING_TACTILE.run(started_at, Duration::ZERO);
        let opacity = raw.clamp(0.0, 1.0);
        let offset = (1.0 - raw) * 16.0;

        let mut inner = div().size_full().relative().opacity(opacity);
        inner = match dir {
            SplitDir::Vertical => inner.left(px(offset)),
            SplitDir::Horizontal => inner.top(px(offset)),
        };

        div()
            .size_full()
            .overflow_hidden()
            .child(inner.child(self.child))
            .into_any_element()
    }
}

/// Baseline duration (ms) for the previously focused pane's glow to fade out.
const PANE_GLOW_FADE_OUT_MS: f32 = 160.0;
/// Baseline stagger delay (ms) before the newly focused pane starts fading in,
/// so the previous pane's glow fades out *first* and then the new pane fades in.
const PANE_GLOW_ENTER_DELAY_MS: f32 = 130.0;
/// Baseline duration (ms) for the newly focused pane's glow to fade in.
const PANE_GLOW_FADE_IN_MS: f32 = 220.0;

struct PaneFocusGlowState {
    active: bool,
    from: f32,
    to: f32,
    cur: f32,
    started_at: Instant,
    delay: Duration,
    duration: Duration,
    running: bool,
}

impl PaneFocusGlowState {
    fn new(active: bool) -> Self {
        let v = if active { 1.0 } else { 0.0 };
        Self {
            active,
            from: v,
            to: v,
            cur: v,
            started_at: Instant::now(),
            delay: Duration::ZERO,
            duration: Duration::ZERO,
            running: false,
        }
    }

    fn advance(&mut self, now: Instant) {
        if !self.running {
            return;
        }
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed < self.delay {
            self.cur = self.from;
            return;
        }
        let move_elapsed = elapsed - self.delay;
        if self.duration.is_zero() || move_elapsed >= self.duration {
            self.cur = self.to;
            self.running = false;
            return;
        }
        let t = (move_elapsed.as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0);
        // EaseOutCubic (`EASE_FLUID`): responsive start, silky decelerating tail.
        let eased = 1.0 - (1.0 - t).powi(3);
        self.cur = self.from + (self.to - self.from) * eased;
    }
}

/// Smooth sequential perimeter focus glow rendered on top of the active split
/// pane: when focus moves from Pane A to Pane B, Pane A's glow fades out first
/// (`160ms`), then Pane B's glow fades in (`220ms` after a `130ms` handoff
/// delay). Combines a crisp `1px` inner rim with a soft `10px` 4-sided edge
/// wash and unmounts to `size_0` when idle so unfocused panes pay zero overdraw.
#[derive(IntoElement)]
struct PaneFocusGlow {
    id: ElementId,
    active: bool,
}

impl RenderOnce for PaneFocusGlow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let init_active = self.active;
        let state = window.use_keyed_state(self.id, cx, |_, _| {
            PaneFocusGlowState::new(init_active)
        });

        let (p, running) = {
            let idle = {
                let read = state.read(cx);
                (!read.running && read.active == self.active).then_some(read.cur)
            };
            if let Some(cur) = idle {
                (cur, false)
            } else {
                state.update(cx, |s, _| {
                    let now = Instant::now();
                    s.advance(now);
                    if s.active != self.active {
                        s.active = self.active;
                        s.from = s.cur;
                        s.to = if self.active { 1.0 } else { 0.0 };
                        s.started_at = now;
                        let mult = speed_multiplier();
                        let frac = (s.to - s.from).abs().clamp(0.0, 1.0);
                        if self.active {
                            // Delay enter only when starting from off (`<= 0.01`)
                            // so rapid focus reversals back to a still-fading pane
                            // resume smoothly without an awkward pause.
                            let delay_ms = if s.cur <= 0.01 {
                                PANE_GLOW_ENTER_DELAY_MS * mult
                            } else {
                                0.0
                            };
                            s.delay = Duration::from_secs_f32((delay_ms / 1000.0).max(0.0));
                            s.duration = Duration::from_secs_f32(
                                (PANE_GLOW_FADE_IN_MS * mult * frac.max(0.05) / 1000.0).max(0.0),
                            );
                        } else {
                            s.delay = Duration::ZERO;
                            s.duration = Duration::from_secs_f32(
                                (PANE_GLOW_FADE_OUT_MS * mult * frac.max(0.05) / 1000.0).max(0.0),
                            );
                        }
                        s.running = frac > f32::EPSILON;
                        if !s.running {
                            s.cur = s.to;
                        }
                    }
                    (s.cur.clamp(0.0, 1.0), s.running)
                })
            }
        };

        if running {
            window.request_animation_frame();
        }
        if p <= 0.001 {
            return div().absolute().size_0().into_any_element();
        }
        let glow = input_border_focused();
        // Same hue at both stops so the fade never drifts gray in Hsla.
        let lit = rgba((glow << 8) | 0x3A);
        let clear = rgba((glow << 8) | 0x00);
        let rim = rgba((glow << 8) | 0x88);
        let glow_px = px(10.0);
        let strip = |angle: f32| {
            linear_gradient(
                angle,
                linear_color_stop(lit, 0.0),
                linear_color_stop(clear, 1.0),
            )
        };

        div()
            .absolute()
            .inset_0()
            .border_1()
            .border_color(rim)
            .opacity(p)
            // Pointer-events: none — purely visual.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(glow_px)
                    .bg(strip(180.0)),
            )
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .w_full()
                    .h(glow_px)
                    .bg(strip(0.0)),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .h_full()
                    .w(glow_px)
                    .bg(strip(90.0)),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_full()
                    .w(glow_px)
                    .bg(strip(270.0)),
            )
            .into_any_element()
    }
}

/// Compact icon button inside a split pane's hover floating pill.
fn render_pane_pill_button(
    id: ElementId,
    icon: &'static str,
    tooltip_text: String,
    danger: bool,
    tooltip_ctrl: Entity<crate::components::tooltip::TooltipController>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let rest_bg = if danger {
        rgba((term_red() << 8) | 0x00)
    } else {
        rgba((btn_bg_hover() << 8) | 0x00)
    };
    let hover_bg = if danger {
        rgba((term_red() << 8) | 0x2A)
    } else {
        rgba((btn_bg_hover() << 8) | 0xE6)
    };
    let rest_icon = rgb(text_muted());
    let hover_icon = rgb(if danger { term_red() } else { text_primary() });
    let tooltip_for_hover = tooltip_ctrl.clone();
    let tooltip_for_click = tooltip_ctrl;

    div()
        .id(id.clone())
        .size(px(20.0))
        .rounded(RADIUS_SM)
        .bg(rest_bg)
        .text_color(rest_icon)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_e, _w, cx| {
            cx.stop_propagation();
        })
        .with_transition(id)
        .on_hover(move |hovered, w, cx| {
            if *hovered {
                tooltip_for_hover.update(cx, |t, cx| {
                    t.show(tooltip_text.clone(), w.mouse_position(), cx);
                });
            } else {
                tooltip_for_hover.update(cx, |t, cx| {
                    t.hide(cx);
                });
            }
        })
        .on_click(move |_e, w, cx| {
            tooltip_for_click.update(cx, |t, cx| t.dismiss(cx));
            on_click(w, cx);
            cx.stop_propagation();
        })
        .transition_on_hover(duration_moderate(), EASE_FLUID, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg).text_color(hover_icon)
            } else {
                el.bg(rest_bg).text_color(rest_icon)
            }
        })
        .child(svg().path(icon).size(px(12.5)))
}

/// Floating top-right action pill rendered over a split pane while hovered in
/// multi-pane mode (`Split Right`, `Split Down`, `Close Pane`). Takes zero
/// terminal rows and unmounts cleanly when hidden.
#[derive(IntoElement)]
struct PaneFloatingPill {
    tab_id: u64,
    pane_id: u64,
    visible: bool,
    tooltip: Entity<crate::components::tooltip::TooltipController>,
    handle: Entity<CrabportApp>,
}

impl RenderOnce for PaneFloatingPill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let presence_id =
            ElementId::Name(format!("pane-pill-presence-{}-{}", self.tab_id, self.pane_id).into());
        let sample = Presence::new(presence_id, self.visible, duration_moderate(), EASE_FLUID)
            .sample(window, cx);
        if !sample.is_mounted() {
            return div().absolute().size_0().into_any_element();
        }
        let p = sample.progress;
        let top_px = 8.0 - (1.0 - p) * 4.0;
        let tab_id = self.tab_id;
        let pane_id = self.pane_id;
        let h_split_r = self.handle.clone();
        let h_split_d = self.handle.clone();
        let h_close = self.handle;

        div()
            .id(ElementId::Name(
                format!("pane-pill-{}-{}", tab_id, pane_id).into(),
            ))
            .absolute()
            .top(px(top_px))
            .right(px(8.0))
            .h(px(26.0))
            .px_1()
            .rounded(RADIUS_MD)
            .bg(rgba((command_bg() << 8) | 0xEB))
            .border_1()
            .border_color(rgba((command_border() << 8) | 0xCC))
            .shadow_md()
            .opacity(p)
            .flex()
            .flex_row()
            .items_center()
            .gap_0p5()
            .when(self.visible, |el| {
                // Do NOT call `.occlude()` here: occluding would block the
                // parent `SplitPaneFrame`'s hitbox behind the pill and fire
                // `hovered = false` the moment the pointer enters the pill.
                // Stopping propagation in Bubble phase (pill paints after
                // `TerminalView`) cleanly prevents clicks from reaching the
                // terminal underneath while keeping pane hover active.
                el.on_mouse_down(MouseButton::Left, |_e, _w, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_up(MouseButton::Left, |_e, _w, cx| {
                    cx.stop_propagation();
                })
            })
            .child(render_pane_pill_button(
                ElementId::Name(format!("pane-split-r-{}-{}", tab_id, pane_id).into()),
                "icons/columns-2.svg",
                t!("terminal.split_right").to_string(),
                false,
                self.tooltip.clone(),
                move |_w, cx| {
                    h_split_r.update(cx, |app, cx| {
                        app.split_pane(tab_id, pane_id, SplitDir::Vertical, cx);
                    });
                },
            ))
            .child(render_pane_pill_button(
                ElementId::Name(format!("pane-split-d-{}-{}", tab_id, pane_id).into()),
                "icons/rows-2.svg",
                t!("terminal.split_down").to_string(),
                false,
                self.tooltip.clone(),
                move |_w, cx| {
                    h_split_d.update(cx, |app, cx| {
                        app.split_pane(tab_id, pane_id, SplitDir::Horizontal, cx);
                    });
                },
            ))
            .child(
                div()
                    .w_px()
                    .h(px(12.0))
                    .mx_0p5()
                    .bg(rgb(border())),
            )
            .child(render_pane_pill_button(
                ElementId::Name(format!("pane-close-{}-{}", tab_id, pane_id).into()),
                "icons/close.svg",
                t!("terminal.close_pane").to_string(),
                true,
                self.tooltip,
                move |_w, cx| {
                    h_close.update(cx, |app, cx| {
                        app.close_pane(tab_id, pane_id, cx);
                    });
                },
            ))
            .into_any_element()
    }
}

/// Interactive wrapper for a single terminal pane: tracks pane hover (for the
/// multi-pane floating pill), runs the lightweight directional enter slide,
/// draws the smooth active-pane focus glow, and handles click-to-focus.
#[derive(IntoElement)]
struct SplitPaneFrame {
    tab_id: u64,
    pane_id: u64,
    is_active: bool,
    multi_pane: bool,
    search_visible: bool,
    enter_dir: Option<SplitDir>,
    view: Option<Entity<TerminalView>>,
    tooltip: Entity<crate::components::tooltip::TooltipController>,
    handle: Entity<CrabportApp>,
}

impl RenderOnce for SplitPaneFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tab_id = self.tab_id;
        let pane_id = self.pane_id;
        let hover_key = ElementId::Name(format!("pane-hover-{}-{}", tab_id, pane_id).into());
        let hover_state = window.use_keyed_state(hover_key, cx, |_, _| false);
        let is_hovered = *hover_state.read(cx);
        let view_id = window.current_view();

        let view_for_focus = self.view.clone();
        let glow_id = ElementId::Name(format!("pane-glow-{}-{}", tab_id, pane_id).into());
        let enter_id = ElementId::Name(format!("pane-enter-{}-{}", tab_id, pane_id).into());

        let mut content = div()
            .id(ElementId::Name(
                format!("pane-{}-{}", tab_id, pane_id).into(),
            ))
            .relative()
            .size_full()
            // Occlude so this pane's hitbox blocks sibling panes' mouse
            // handlers — without this, overlapping hitboxes (e.g. when the
            // resizable-panel flex layout doesn't fully clip children) cause a
            // single click to fire `on_mouse_down` on *every* pane, re-focusing
            // the wrong one.
            .occlude()
            .on_hover({
                let hover_state = hover_state.clone();
                move |hovered, _w, cx| {
                    let changed = hover_state.update(cx, |s, _| {
                        if *s != *hovered {
                            *s = *hovered;
                            true
                        } else {
                            false
                        }
                    });
                    if changed {
                        cx.notify(view_id);
                    }
                }
            })
            .on_mouse_down(MouseButton::Left, {
                let handle = self.handle.clone();
                move |_e, w, cx| {
                    handle.update(cx, |app, cx| {
                        app.focus_pane(tab_id, pane_id, cx);
                    });
                    if let Some(view) = &view_for_focus {
                        let fh = view.read_with(cx, |v, cx| v.focus_handle(cx));
                        w.focus(&fh, cx);
                    }
                    cx.stop_propagation();
                }
            });

        if let Some(view) = self.view {
            content = content.child(view);
        }

        // Glow paints after TerminalView (which fills opaque `term_bg`) and
        // smoothly fades out even when collapsing back to single-pane mode.
        content = content
            .child(PaneFocusGlow {
                id: glow_id,
                active: self.multi_pane && self.is_active,
            })
            .child(PaneFloatingPill {
                tab_id,
                pane_id,
                visible: self.multi_pane
                    && is_hovered
                    && !(self.is_active && self.search_visible),
                tooltip: self.tooltip,
                handle: self.handle,
            });

        PaneEnterTransition {
            id: enter_id,
            enter_dir: self.enter_dir,
            child: content.into_any_element(),
        }
    }
}

/// Render a single terminal pane with click-to-focus, smooth focus glow,
/// lightweight split-enter slide, and multi-pane hover action pill.
#[allow(clippy::too_many_arguments)]
fn render_pane(
    pane_id: u64,
    active_pane: u64,
    multi_pane: bool,
    search_visible: bool,
    enter_dir: Option<SplitDir>,
    tab_id: u64,
    pane_views: &HashMap<u64, Entity<TerminalView>>,
    tooltip: &Entity<crate::components::tooltip::TooltipController>,
    handle: &Entity<CrabportApp>,
) -> impl IntoElement {
    SplitPaneFrame {
        tab_id,
        pane_id,
        is_active: pane_id == active_pane,
        multi_pane,
        search_visible,
        enter_dir,
        view: pane_views.get(&pane_id).cloned(),
        tooltip: tooltip.clone(),
        handle: handle.clone(),
    }
}

/// The pane id of the first leaf under a node (used to key dividers).
fn leaf_pane_id(node: &SplitNode) -> u64 {
    match node {
        SplitNode::Pane(id) => *id,
        SplitNode::Split { a, .. } => leaf_pane_id(a),
    }
}

/// A compact icon button for the bottom terminal status bar (split right /
/// split down / panel toggle). Ghost style at rest, subtle surface tint when
/// hovered or active (e.g. when the right-hand panel is open). Uses the global
/// [`TooltipController`] for hover tooltips with fade-in/out.
fn render_toolbar_action_button(
    id: &'static str,
    icon: &'static str,
    tooltip_text: String,
    active: bool,
    tooltip_ctrl: Entity<crate::components::tooltip::TooltipController>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let btn_id = ElementId::Name(format!("{}-btn", id).into());
    let hover_bg = rgba((surface_hover() << 8) | 0xFF);
    let active_bg = rgba((surface_active() << 8) | 0xCC);
    let rest_bg = if active {
        active_bg
    } else {
        rgba((surface_hover() << 8) | 0x00)
    };
    let tooltip_text_clone = tooltip_text.clone();
    let tooltip_for_click = tooltip_ctrl.clone();
    div()
        .id(btn_id.clone())
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.0))
        .rounded(RADIUS_SM)
        .cursor_pointer()
        // Pre-set the rest bg so the transition registry has a concrete
        // `Some(bg)` to interpolate *from* on hover-in.
        .bg(rest_bg)
        // `on_hover` / `on_click` must be on the AnimatedWrapper (i.e. after
        // `with_transition`), not on the raw div — the wrapper's own render
        // also calls `on_hover` internally and panics if one is already set.
        .with_transition(btn_id)
        .on_hover(move |hovered, w, cx| {
            if *hovered {
                tooltip_ctrl.update(cx, |t, cx| {
                    t.show(tooltip_text_clone.clone(), w.mouse_position(), cx);
                });
            } else {
                tooltip_ctrl.update(cx, |t, cx| {
                    t.hide(cx);
                });
            }
        })
        .on_click(move |_e, w, cx| {
            tooltip_for_click.update(cx, |t, cx| t.dismiss(cx));
            on_click(w, cx);
            cx.stop_propagation();
        })
        .transition_on_hover(duration_fast(), EASE_STANDARD, move |hovered, el| {
            if *hovered {
                el.bg(hover_bg)
            } else {
                el.bg(rest_bg)
            }
        })
        .child(
            svg()
                .path(icon)
                .size(px(14.0))
                .text_color(rgb(if active {
                    text_primary()
                } else {
                    text_muted()
                })),
        )
}
