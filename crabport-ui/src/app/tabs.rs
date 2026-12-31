//! Tab lifecycle methods for `CrabportApp` (home/terminal switching, SSH
//! tabs, activation, closing, and the command-palette toggle).

use std::sync::Arc;

use gpui::*;
use crabport_core::t;

use super::{CrabPortTab, CrabportApp, Tab, TabKind, ToggleCommand};
use crate::components::button::Button;
use crate::components::notification::{Notification, NotificationLevel};
use crate::views::terminal::TerminalView;
use crate::views::terminal::connection_overlay::{
    ConnectionLogLevel, ConnectionOverlayState, SharedOverlayState,
};
use crate::views::terminal::split::{SplitDir, SplitSide, SplitTree};
use crabport_serial::backend::SerialBackend;
use crabport_serial::session::SerialConnectionInfo;
use crabport_ssh::backend::SshBackend;
use crabport_ssh::session::SshConnectionInfo;
use crabport_telnet::backend::TelnetBackend;
use crabport_telnet::session::TelnetConnectionInfo;
use crabport_terminal::terminal::SftpTransferKind;

impl CrabportApp {
    // -----------------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------------

    pub fn is_home_active(&self) -> bool {
        self.tabs
            .iter()
            .find(|t| t.id == self.active_tab_id)
            .map(|t| t.kind == TabKind::Home)
            .unwrap_or(false)
    }

    pub fn add_tab(&mut self, cx: &mut Context<Self>) -> u64 {
        self.add_tab_with_cwd(None, cx)
    }

    /// Open a new local-terminal tab, optionally starting the child shell
    /// in `cwd`. Used by the macOS "Open in CrabPort" entry point so a
    /// folder right-clicked in Finder opens a terminal already cd'd
    /// into it. `None` defaults to the user's home directory — better
    /// than the GUI app's process cwd (which is `/` on macOS and can't
    /// be `cd`'d out of by a naive user).
    pub fn add_tab_with_cwd(
        &mut self,
        cwd: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> u64 {
        // `None` → default to the user's home directory. We resolve this
        // here (rather than letting `PendingPtyBackend` inherit the
        // process cwd) because GUI-launched macOS apps start with cwd `/`,
        // and a fresh tab landing in `/` is a poor default. SSH / Telnet
        // tabs bypass this entirely (they have their own login shell).
        let cwd = cwd.or_else(|| dirs::home_dir());

        // Tab title: `<dir>-<shell>` (e.g. `Downloads-zsh`). The shell
        // name is derived from `$SHELL` here as an initial guess; once the
        // PTY reader's `ProcessWatcher` fires, it corrects this to the
        // actual foreground process name. Falls back to `Terminal-<id>`
        // (`next_tab_id` is the id `push_tab` is about to assign) only if
        // cwd resolution fails (very unusual).
        let title = cwd
            .as_ref()
            .map(|p| {
                tab_title_from_process(p, &shell_basename().unwrap_or_else(|| "sh".to_string()))
            })
            .unwrap_or_else(|| format!("Terminal-{}", self.next_tab_id));
        let id = self.push_tab(title, false);

        let terminal_view = cx.new(|cx| TerminalView::new_with_cwd(id, cwd, cx));

        self.wire_sftp_transfer_toasts(&terminal_view, cx);
        self.finish_tab_registration(id, terminal_view, cx);
        id
    }

    /// Append a fresh terminal tab to the tab strip and return its id.
    fn push_tab(&mut self, title: String, is_remote: bool) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        self.tabs.push(Tab {
            id,
            title,
            kind: TabKind::Terminal,
            is_remote,
        });
        id
    }

    /// Auto-close pane `pane_id` inside tab `tab_id` when its terminal backend
    /// reports closed (child shell exited / remote session ended). Because
    /// `close_pane` closes the whole tab when the last pane exits, this single
    /// helper works identically for single-pane and multi-pane tabs — and
    /// prevents a primary pane exit from nuking sibling panes after a split or
    /// merge. Uses a weak handle so closing the macOS window releases
    /// `CrabportApp` cleanly; if the backend exits while parked in macOS
    /// background, removes the pane/tab from `ParkedMainState`.
    fn wire_pane_backend_closed(
        &self,
        terminal_view: &Entity<TerminalView>,
        tab_id: u64,
        pane_id: u64,
        cx: &mut Context<Self>,
    ) {
        let app_handle = cx.entity().downgrade();
        terminal_view.update(cx, |view, _cx| {
            view.set_on_backend_closed(move |cx| {
                if let Some(app) = app_handle.upgrade() {
                    app.update(cx, |app, cx| {
                        app.close_pane(tab_id, pane_id, cx);
                    });
                } else {
                    crate::app::remove_parked_pane_or_tab(tab_id, Some(pane_id), cx);
                }
            });
        });
    }

    /// Wire the SFTP feedback callbacks onto a freshly created terminal
    /// view. Used by the local-tab and SSH-tab creators — Telnet / Serial
    /// tabs have no SFTP and don't call this.
    fn wire_sftp_transfer_toasts(
        &self,
        terminal_view: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        // Re-render the app when SFTP transfer progress changes so the
        // toolbar (rendered in `render_content`) picks up the latest
        // snapshot. We use a dedicated callback rather than observing the
        // whole view to avoid re-rendering the app on every terminal frame
        // pump tick (~120Hz during output).
        let app_handle = cx.entity().downgrade();
        let transfers_for_progress = self.app_ctx.transfers.clone();
        terminal_view.update(cx, |view, _cx| {
            view.set_on_sftp_progress_changed(move |cx| {
                let _ = app_handle.update(cx, |_, cx| cx.notify());
                // Keep the open transfer panel animating: it reads the job's
                // control handle directly, so it needs a repaint when the
                // backend pushes new byte counts.
                let _ = transfers_for_progress.update(cx, |c, cx| {
                    if c.is_open() {
                        cx.notify();
                    }
                });
            });
        });

        // Surface a toast notification when an SFTP transfer finishes so the
        // user gets clear success/failure feedback even if the SFTP panel is
        // closed or scrolled out of view. The `t!` lookups stay inside the
        // closure so the toast text follows the language active at toast
        // time, not the language at tab-creation time.
        let app_handle = cx.entity().downgrade();
        let transfers_for_history = self.app_ctx.transfers.clone();
        terminal_view.update(cx, |view, _cx| {
            view.set_on_sftp_transfer_finished(move |kind, success, message, cx| {
                // Keep the transfer panel in sync: a finished job is retired
                // into history on its next render.
                let _ = transfers_for_history.update(cx, |_, cx| cx.notify());
                // Uploads / downloads are recorded by the transfer center
                // when it retires their job; directory navigation failures
                // only surface as toasts, not transfer-history records.
                if !matches!(
                    kind,
                    SftpTransferKind::Upload
                        | SftpTransferKind::Download
                        | SftpTransferKind::Navigate
                ) {
                    let record = crate::views::sftp::TransferRecord {
                        kind,
                        success,
                        message: message.clone(),
                        finished_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0),
                    };
                    let _ = transfers_for_history.update(cx, |c, cx| c.push(record, cx));
                }
                let perm_denied =
                    !success && crate::views::sftp::pane::is_sftp_permission_error(&message);
                let _ = app_handle.update(cx, |app, cx| {
                    let (mut title, message_notif, level, duration) = match (kind, success) {
                        (SftpTransferKind::Download, true) => (
                            t!("sftp.notif_download_done_title").to_string(),
                            t!("sftp.notif_download_done_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Success,
                            std::time::Duration::from_secs(3),
                        ),
                        (SftpTransferKind::Download, false) => (
                            t!("sftp.notif_download_failed_title").to_string(),
                            t!("sftp.notif_download_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        (SftpTransferKind::Upload, true) => (
                            t!("sftp.notif_upload_done_title").to_string(),
                            t!("sftp.notif_upload_done_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Success,
                            std::time::Duration::from_secs(3),
                        ),
                        (SftpTransferKind::Upload, false) => (
                            t!("sftp.notif_upload_failed_title").to_string(),
                            t!("sftp.notif_upload_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        // Rename: success is silent (no notification), only
                        // surface a toast on failure.
                        (SftpTransferKind::Rename, true) => return,
                        (SftpTransferKind::Rename, false) => (
                            t!("sftp.notif_rename_failed_title").to_string(),
                            t!("sftp.notif_rename_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        // Edit: success is silent, only upload/save
                        // failures surface a toast.
                        (SftpTransferKind::Edit, true) => return,
                        (SftpTransferKind::Edit, false) => (
                            t!("sftp.notif_edit_save_failed_title").to_string(),
                            t!(
                                "sftp.notif_edit_save_failed_msg",
                                message = message.as_str()
                            )
                            .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        (SftpTransferKind::Delete, true) => (
                            t!("sftp.notif_delete_done_title").to_string(),
                            t!("sftp.notif_delete_done_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Success,
                            std::time::Duration::from_secs(3),
                        ),
                        (SftpTransferKind::Delete, false) => (
                            t!("sftp.notif_delete_failed_title").to_string(),
                            t!("sftp.notif_delete_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        // Mkdir: silent on success (the directory listing
                        // refresh surfaces the new folder); only failures toast.
                        (SftpTransferKind::Mkdir, true) => return,
                        (SftpTransferKind::Mkdir, false) => (
                            t!("sftp.notif_mkdir_failed_title").to_string(),
                            t!("sftp.notif_mkdir_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                        // Navigate: only failures (e.g. permission denied) toast.
                        (SftpTransferKind::Navigate, true) => return,
                        (SftpTransferKind::Navigate, false) => (
                            t!("sftp.notif_navigate_failed_title").to_string(),
                            t!("sftp.notif_navigate_failed_msg", message = message.as_str())
                                .to_string(),
                            NotificationLevel::Danger,
                            std::time::Duration::from_secs(5),
                        ),
                    };
                    if perm_denied {
                        title = t!("sftp.notif_permission_denied_title").to_string();
                    }
                    app.app_ctx.notifications.update(cx, |c, cx| {
                        c.show(
                            Notification::new(title)
                                .level(level)
                                .message(message_notif)
                                .duration(duration),
                            cx,
                        );
                    });
                    cx.notify();
                });
            });
        });
    }

    /// Shared tail of every tab creator: wire the pane-focus and
    /// cwd-changed callbacks, register the view, initialize the single-pane
    /// split tree, and activate the tab. Callback wiring intentionally
    /// happens BEFORE `terminal_views.insert` / `init_split_for_tab`.
    fn finish_tab_registration(
        &mut self,
        id: u64,
        terminal_view: Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        // Sync the split tree's active pane when this pane receives keyboard
        // focus (e.g. via Tab cycling), so `split_active_pane` and the
        // toolbar follow keyboard focus, not just mouse clicks.
        self.register_pane_focus_callback(&terminal_view, cx);
        self.register_cwd_changed_callback(&terminal_view, cx);
        if let Some(hid) = terminal_view.read(cx).host_id() {
            let cached_os = self
                .hosts
                .iter()
                .find(|h| h.id == hid)
                .and_then(|h| h.os_id.clone());
            let app_weak = cx.entity().downgrade();
            terminal_view.update(cx, |view, _cx| {
                view.set_cached_os_id(cached_os);
                view.set_on_os_detected(move |host_id, os_id, cx| {
                    let _ = app_weak.update(cx, |app, cx| {
                        if let Some(h) = app.hosts.iter_mut().find(|h| h.id == host_id) {
                            h.os_id = Some(os_id);
                        }
                        cx.notify();
                    });
                });
            });
        }

        self.terminal_views.insert(id, terminal_view.clone());
        let pane_id = self.init_split_for_tab(id, terminal_view.clone());
        self.wire_pane_backend_closed(&terminal_view, id, pane_id, cx);

        self.active_tab_id = id;
    }

    /// Wire the persistent connection-history recorder onto a freshly
    /// created remote terminal view. The view fires the callback exactly
    /// once per connection attempt (including reconnects), and each firing
    /// inserts one row into the `connection_history` table with this
    /// connection's metadata plus the attempt's outcome.
    fn wire_connection_history(
        &self,
        terminal_view: &Entity<TerminalView>,
        name: &str,
        kind: crabport_core::credential::HostKind,
        address: &str,
        port: u16,
        username: &str,
        cx: &mut Context<Self>,
    ) {
        use crabport_core::store::{ConnectionEvent, ConnectionStatus};

        let store = crate::app_state::AppState::store(cx);
        let app_handle = cx.entity().downgrade();
        let history_view = self.app_ctx.history_view.clone();
        let template = ConnectionEvent {
            id: 0,
            name: name.to_string(),
            kind,
            address: address.to_string(),
            port,
            username: username.to_string(),
            status: ConnectionStatus::Success,
            error: None,
            created_at: 0,
        };
        terminal_view.update(cx, |view, _cx| {
            view.set_on_connection_result(move |success, error, cx| {
                let mut event = template.clone();
                event.status = if success {
                    ConnectionStatus::Success
                } else {
                    ConnectionStatus::Failed
                };
                event.error = error;
                let _ = store.lock().add_connection_event(&event);
                crate::app_state::AppState::invalidate_connection_history(cx);
                // Repaint so an open History page picks up the new row.
                history_view.update(cx, |_, cx| cx.notify());
                let _ = app_handle.update(cx, |_, cx| cx.notify());
            });
        });
    }

    pub fn add_ssh_tab(
        &mut self,
        name: &str,
        host_id: Option<i64>,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        private_key: Option<&str>,
        passphrase: Option<&str>,
        proxy: Option<crabport_core::credential::ProxyConfig>,
        startup_command: Option<&str>,
        jump_hosts: Vec<crabport_ssh::session::JumpHostInfo>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.push_tab(name.to_string(), true);

        let mut info = SshConnectionInfo::new(host, username, password).with_port(port);
        if let Some(pk) = private_key {
            info = info.with_private_key(pk, passphrase.map(|s| s.to_string()));
        }
        if let Some(p) = proxy {
            info = info.with_proxy(p);
        }
        if let Some(sc) = startup_command {
            if !sc.is_empty() {
                info = info.with_startup_command(sc);
            }
        }
        if !jump_hosts.is_empty() {
            info = info.with_jump_hosts(jump_hosts);
        }
        let info_for_view = info.clone();
        let cols: usize = 80;
        let rows: usize = 24;

        // Create the overlay state early so the SSH backend callback can write to it
        let overlay: SharedOverlayState =
            std::sync::Arc::new(parking_lot::Mutex::new(ConnectionOverlayState::new()));
        let overlay_cb = overlay.clone();

        // Host-key verifier: pushes a confirmation prompt into the overlay
        // when the server presents an unknown key, and awaits the user's
        // decision (TOFU). See `make_host_key_verifier` for the repaint
        // mechanism.
        let verifier =
            crate::views::terminal::connection_overlay::make_host_key_verifier(overlay.clone());

        let backend = Arc::new(SshBackend::new(
            info,
            cols as u16,
            rows as u16,
            Arc::new(move |msg: String| {
                overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
            }),
            Some(verifier),
        ));
        // Clone the backend as a `CrabPortTunnel` source before it's moved
        // into the `TerminalView` (coerced to `Arc<dyn CrabPortTerminal>`).
        // `SshBackend` implements `CrabPortTunnel`, so the panel can reuse
        // this tab's SSH connection for borrowed tunnels.
        let tunnel_source: Arc<dyn crabport_ssh::CrabPortTunnel> = backend.clone();
        let terminal_view = cx.new(|cx| {
            TerminalView::with_backend_and_host_and_overlay(
                backend,
                cols,
                rows,
                format!("{}@{}", username, host),
                host_id,
                overlay,
                Some(info_for_view),
                None, // no TelnetConnectionInfo for SSH
                None, // no SerialConnectionInfo for SSH
                id,
                cx,
            )
        });
        // Record this connection attempt (and future reconnects) in the
        // persistent connection history.
        self.wire_connection_history(
            &terminal_view,
            name,
            crabport_core::credential::HostKind::Ssh,
            host,
            port,
            username,
            cx,
        );

        self.wire_sftp_transfer_toasts(&terminal_view, cx);

        // Wire the `CrabPortTunnel` source captured above into the view so
        // the Tunnels panel can start borrowed tunnels reusing this tab's
        // SSH connection.
        terminal_view.update(cx, |view, _cx| {
            view.set_tunnel_source(tunnel_source);
        });

        self.finish_tab_registration(id, terminal_view, cx);
        id
    }

    /// Open a Telnet terminal tab. Mirrors `add_ssh_tab` but uses the
    /// `TelnetBackend` (raw TCP + IAC negotiation, no SFTP / tunnels).
    /// Credentials are not auto-sent in v1 — the server's `login:` /
    /// `Password:` prompts pass through to the terminal so the user types
    /// them. The password field is still persisted so saved hosts reconnect
    /// without re-entry (a future auto-login flow can consume it).
    pub fn add_telnet_tab(
        &mut self,
        name: &str,
        host_id: Option<i64>,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        proxy: Option<crabport_core::credential::ProxyConfig>,
        startup_command: Option<&str>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let mut info = TelnetConnectionInfo::new(host, username, password).with_port(port);
        if let Some(p) = proxy {
            info = info.with_proxy(p);
        }
        if let Some(sc) = startup_command {
            if !sc.is_empty() {
                info = info.with_startup_command(sc);
            }
        }
        let info_for_view = info.clone();
        self.add_simple_remote_tab(
            name,
            host_id,
            format!("{}@{}", username, host),
            crabport_core::credential::HostKind::Telnet,
            host,
            port,
            username,
            Some(info_for_view), // TelnetConnectionInfo for reconnect
            None,                // no SerialConnectionInfo for telnet
            move |on_status| Arc::new(TelnetBackend::new(info, 80, 24, on_status)),
            cx,
        )
    }

    /// Open a Serial terminal tab. Mirrors `add_telnet_tab` but uses the
    /// `SerialBackend` (local serial port, raw bytes, no protocol
    /// negotiation / SFTP / tunnels). Unlike SSH/Telnet, `SerialBackend`
    /// takes no cols/rows (serial has no terminal size — resize is a no-op).
    /// The tab title is the device path (e.g. `/dev/ttyUSB0`).
    pub fn add_serial_tab(
        &mut self,
        name: &str,
        host_id: Option<i64>,
        device: &str,
        baud_rate: u32,
        data_bits: u8,
        parity: &str,
        stop_bits: u8,
        flow_control: &str,
        startup_command: Option<&str>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let mut info = SerialConnectionInfo::new(device)
            .with_baud_rate(baud_rate)
            .with_data_bits(data_bits)
            .with_parity(parity)
            .with_stop_bits(stop_bits)
            .with_flow_control(flow_control);
        if let Some(sc) = startup_command {
            if !sc.is_empty() {
                info = info.with_startup_command(sc);
            }
        }
        let info_for_view = info.clone();
        // Serial has no port/username — the device path is the address,
        // port 0 renders as "—".
        self.add_simple_remote_tab(
            name,
            host_id,
            name.to_string(),
            crabport_core::credential::HostKind::Serial,
            device,
            0,
            "",
            None,                // no TelnetConnectionInfo for serial
            Some(info_for_view), // SerialConnectionInfo for reconnect
            move |on_status| Arc::new(SerialBackend::new(info, on_status)),
            cx,
        )
    }

    /// Shared implementation of [`Self::add_telnet_tab`] /
    /// [`Self::add_serial_tab`]: push the tab, create the status overlay,
    /// build the backend via `make_backend` (which receives the overlay's
    /// Info-level logging callback), create the view, and wire connection
    /// history + auto-close + registration. SSH tabs don't go through here
    /// — their extra steps (host-key verifier, tunnel-source capture, SFTP
    /// toast wiring) stay explicit in `add_ssh_tab`.
    #[allow(clippy::too_many_arguments)]
    fn add_simple_remote_tab(
        &mut self,
        name: &str,
        host_id: Option<i64>,
        host_label: String,
        kind: crabport_core::credential::HostKind,
        address: &str,
        port: u16,
        username: &str,
        telnet_info: Option<TelnetConnectionInfo>,
        serial_info: Option<SerialConnectionInfo>,
        make_backend: impl FnOnce(
            Arc<dyn Fn(String) + Send + Sync>,
        ) -> Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.push_tab(name.to_string(), true);

        // Telnet / Serial have no host-key verification, but the connection
        // overlay is still used for status logging ("Connecting to …",
        // "TCP connection established" / "Opening serial port …").
        let overlay: SharedOverlayState =
            std::sync::Arc::new(parking_lot::Mutex::new(ConnectionOverlayState::new()));
        let overlay_cb = overlay.clone();

        let backend = make_backend(Arc::new(move |msg: String| {
            overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
        }));
        let terminal_view = cx.new(|cx| {
            TerminalView::with_backend_and_host_and_overlay(
                backend,
                80,
                24,
                host_label,
                host_id,
                overlay,
                None, // no SshConnectionInfo for telnet / serial
                telnet_info,
                serial_info,
                id,
                cx,
            )
        });
        // Record this connection attempt (and future reconnects) in the
        // persistent connection history.
        self.wire_connection_history(&terminal_view, name, kind, address, port, username, cx);

        self.finish_tab_registration(id, terminal_view, cx);
        id
    }

    pub fn activate_tab(&mut self, id: u64) {
        if self.tabs.iter().any(|t| t.id == id) {
            self.active_tab_id = id;
        }
    }

    pub fn close_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if id == 0 || id == 1 {
            // Home and SFTP tabs are permanent — never closeable.
            return;
        }

        // Find the tab before removing it, to know if it had a close button
        let tab = self.tabs.iter().find(|t| t.id == id);
        let is_home_tab = tab.map(|t| t.kind == TabKind::Home).unwrap_or(true);

        // Clean up gpui-animation state
        let tab_btn_id = ElementId::Name(format!("tab-{}", id).into());
        let tab_wrapper_id = ElementId::Name(format!("tab-wrapper-{}", id).into());
        Button::cleanup_animation(&tab_btn_id, !is_home_tab);
        gpui_animation::reset_transition(&tab_wrapper_id);

        if let Some(view) = self.terminal_views.remove(&id) {
            view.update(cx, |v, _cx| {
                v.close();
            });
        }
        // Tear down every pane belonging to this tab: close each pane's
        // backend and drop its view from the pane registry.
        if let Some(tree) = self.split_trees.remove(&id) {
            for pane_id in tree.pane_ids() {
                if let Some(view) = self.pane_views.remove(&pane_id) {
                    view.update(cx, |v, _cx| v.close());
                }
                // Clear last-focused record if it pointed at one of these.
                if self.last_focused_pane == Some(pane_id) {
                    self.last_focused_pane = None;
                }
            }
        }
        // Drop this tab's unified AI panel and per-tab panel state.
        self.ai_panels.remove(&id);
        self.panel_active_tab.remove(&id);
        self.panel_open.remove(&id);
        self.app_ctx.tunnels_panel.update(cx, |panel, cx| {
            panel.forget_tab(id);
            cx.notify();
        });
        // Tear down any borrowed tunnels that were started from this tab —
        // they reuse the tab's SSH session, so closing the tab must stop
        // them (otherwise they'd be left pointing at a dead session).
        // Owned tunnels (started from the Tunnels page) are left alone.
        let tunnels = self.app_ctx.tunnels.clone();
        let app_entity = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            tunnels.teardown_for_tab(id).await;
            let _ = app_entity.update(cx, |_, cx| cx.notify());
        })
        .detach();
        self.tabs.retain(|t| t.id != id);
        if self.active_tab_id == id {
            self.active_tab_id = 0;
        }
    }

    // -----------------------------------------------------------------------
    // Split panes
    // -----------------------------------------------------------------------

    /// Allocate a fresh, unique pane id.
    fn alloc_pane_id(&mut self) -> u64 {
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        id
    }

    /// Register a freshly-created terminal tab's single pane in the split
    /// registry. Called from `add_tab` / `add_ssh_tab` / `add_telnet_tab`
    /// after the [`TerminalView`] is created and inserted into
    /// `terminal_views`. Initializes a single-pane [`SplitTree`] and the
    /// pane-view registry.
    pub fn init_split_for_tab(&mut self, tab_id: u64, view: Entity<TerminalView>) -> u64 {
        let pane_id = self.alloc_pane_id();
        self.pane_views.insert(pane_id, view);
        self.split_trees.insert(tab_id, SplitTree::single(pane_id));
        pane_id
    }

    /// Return the active pane id and all `(pane_id, view)` pairs in layout
    /// order for terminal tab `tab_id`. Used by the per-tab AI panel so one
    /// conversation can inspect and drive every split pane in the window.
    pub fn tab_terminal_views(
        &self,
        tab_id: u64,
    ) -> Option<(u64, Vec<(u64, Entity<TerminalView>)>)> {
        let tree = self.split_trees.get(&tab_id)?;
        let panes = tree
            .pane_ids()
            .into_iter()
            .filter_map(|pid| self.pane_views.get(&pid).cloned().map(|v| (pid, v)))
            .collect::<Vec<_>>();
        if panes.is_empty() {
            return None;
        }
        Some((tree.active_pane, panes))
    }

    /// Build a fresh [`AiSession`] bound to `tab_id` with a live
    /// registry-command drain task on the UI thread. Shared by the right-hand
    /// AI panel, restored panels, and inline Blocks `/agent` blocks.
    pub(crate) fn make_ai_session_for_tab(
        &self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> crate::views::panel::ai::AiSession {
        let (registry_commands, command_rx) = async_channel::unbounded();
        let app = cx.entity().downgrade();
        let app_for_session = app.clone();
        cx.spawn(async move |_this, cx| {
            use crate::views::panel::ai::RegistryCommand;
            while let Ok(command) = command_rx.recv().await {
                let _ = app.update(cx, |app, cx| match command {
                    RegistryCommand::Open { config_id, tab_id } => {
                        app.start_tunnel_borrowed(config_id, tab_id, cx)
                    }
                    RegistryCommand::Close(config_id) => app.stop_tunnel(config_id, cx),
                    RegistryCommand::Delete(config_id) => app.remove_tunnel(config_id, cx),
                });
            }
        })
        .detach();
        crate::views::panel::ai::AiSession {
            tab_id,
            app: app_for_session,
            tunnels: self.app_ctx.tunnels.clone(),
            registry_commands,
        }
    }

    /// The AI panel bound to `tab_id`, created on first use.
    ///
    /// Panels are per terminal tab: one conversation spans all split panes
    /// inside the tab so the AI agent can inspect and drive every connected
    /// terminal in that window. Returns `None` for non-terminal tabs.
    pub fn ai_panel_for(
        &mut self,
        tab_id: u64,
        cx: &mut Context<Self>,
    ) -> Option<Entity<crate::views::panel::ai::AiPanel>> {
        if let Some(panel) = self.ai_panels.get(&tab_id) {
            return Some(panel.clone());
        }
        if !self.split_trees.contains_key(&tab_id) {
            return None;
        }
        let session = self.make_ai_session_for_tab(tab_id, cx);
        let panel = cx.new(|_cx| crate::views::panel::ai::AiPanel::new(session));
        self.ai_panels.insert(tab_id, panel.clone());
        Some(panel)
    }

    /// Resolve the real pane id (the key in `pane_views`) for `view_id` by
    /// entity id, or `None` if the view isn't registered as a pane. Using
    /// `EntityId` (rather than cloning `Entity<TerminalView>`) avoids a strong
    /// self-reference cycle that would leak every closed terminal tab.
    fn resolve_pane_id(&self, view_id: EntityId) -> Option<u64> {
        self.pane_views
            .iter()
            .find(|(_, v)| v.entity_id() == view_id)
            .map(|(p, _)| *p)
    }

    /// Point `terminal_views[tab_id]` at `pane_id`'s view (when the pane is
    /// registered) so the toolbar / right-hand panel follow the active pane.
    fn sync_active_pane_view(&mut self, tab_id: u64, pane_id: u64) {
        if let Some(view) = self.pane_views.get(&pane_id).cloned() {
            self.terminal_views.insert(tab_id, view);
        }
    }

    /// Move keyboard focus to `pane_id` on the next render — where a
    /// `&mut Window` is available — and record it as the last-focused pane.
    fn focus_pane_next_frame(&mut self, pane_id: u64, cx: &mut Context<Self>) {
        self.pending_focus_pane = Some(pane_id);
        self.last_focused_pane = Some(pane_id);
        cx.notify();
    }

    /// Close the currently-focused pane of `tab_id`. If the tab has only one
    /// pane left, the whole tab is closed (mirrors `close_tab`). This is the
    /// entry point for the tab-bar close button: instead of killing all
    /// panes at once, it closes just the focused one.
    pub fn close_active_pane_or_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let active_pane = self.split_trees.get(&tab_id).map(|t| t.active_pane);
        match active_pane {
            Some(pane_id) => {
                // close_pane closes just that pane, and closes the tab if it
                // was the last one.
                self.close_pane(tab_id, pane_id, cx);
            }
            None => {
                // No split tree (e.g. Home tab) → close the whole tab.
                self.close_tab(tab_id, cx);
            }
        }
    }

    /// Split the active pane of the active tab in `dir`. Creates a new local
    /// PTY [`TerminalView`] for the new pane, registers it, and splices it
    /// into the split tree. The new pane becomes active. No-op if the active
    /// tab isn't a terminal tab.
    ///
    /// The pane being split is the **keyboard-focused** pane (not just the
    /// last-clicked one). We find it by scanning the active tab's panes for
    /// the one whose `TerminalView::is_focused()` returns true, falling back
    /// to the tree's `active_pane` if none reports focus (e.g. focus is
    /// elsewhere but the user invokes split via the toolbar button).
    pub fn split_active_pane(&mut self, dir: SplitDir, cx: &mut Context<Self>) {
        let tab_id = self.active_tab_id;
        let Some(tree) = self.split_trees.get(&tab_id).cloned() else {
            return;
        };
        // The pane being split is the **keyboard-focused** pane. We find
        // it by scanning the active tab's panes for the one whose
        // `TerminalView::is_focused()` returns true — this is tracked
        // synchronously via the `on_focus`/`on_blur` listeners (no
        // `cx.defer`), so it reflects the *current* focus even when the
        // `on_focused` callback (which updates `last_focused_pane`) is
        // still pending. This fixes the "split targets the wrong pane"
        // race where the user clicks pane B and immediately triggers
        // split — the deferred `on_focused` hadn't run yet, so
        // `last_focused_pane` still pointed at the previous pane.
        //
        // Fallbacks: `last_focused_pane` (covers the case where focus
        // moved to a non-terminal element like the split toolbar button,
        // so no pane reports `is_focused`), then the tree's `active_pane`.
        let focused_pane = self
            .pane_views
            .iter()
            .find(|(p, v)| tree.root.find_pane(**p) && v.read_with(cx, |view, _| view.is_focused()))
            .map(|(p, _)| *p);
        let active_pane = focused_pane
            .or_else(|| self.last_focused_pane.filter(|&p| tree.root.find_pane(p)))
            .unwrap_or(tree.active_pane);
        self.split_pane(tab_id, active_pane, dir, cx);
    }

    /// Split a specific pane (`target_pane`) within `tab_id` in `dir`. Used by
    /// both [`Self::split_active_pane`] and each pane's hover floating pill so
    /// clicking split on an unfocused pane splits *that* pane directly.
    pub fn split_pane(&mut self, tab_id: u64, target_pane: u64, dir: SplitDir, cx: &mut Context<Self>) {
        if !self
            .split_trees
            .get(&tab_id)
            .is_some_and(|t| t.root.find_pane(target_pane))
        {
            return;
        }
        let new_pane_id = self.alloc_pane_id();

        // Create an independent new PTY/channel for the split pane.
        // `spawn_channel` asks the backend to open a new channel on the
        // existing connection (SSH: new session channel; local: new shell).
        // For Telnet (no channel multiplexing), it returns `None` and we
        // fall back to creating a new TelnetBackend (new TCP connection).
        let view = if let Some(src) = self.pane_views.get(&target_pane).cloned() {
            let count = new_pane_id;
            // Extract the backend + metadata from the source view. `spawn_channel`
            // is synchronous (SSH uses `TOKIO.block_on` internally) so we can
            // call it here without a TerminalView context.
            let spawned_backend = src.read_with(cx, |v, _| v.spawn_channel_backend(80, 24));
            let host = src.read_with(cx, |v, _| v.remote_host().to_string());
            let host_id = src.read_with(cx, |v, _| v.host_id());
            let overlay = src.read_with(cx, |v, _| v.overlay_state());
            let ssh_info = src.read_with(cx, |v, _| v.ssh_info().cloned());
            let telnet_info = src.read_with(cx, |v, _| v.telnet_info().cloned());
            let serial_info = src.read_with(cx, |v, _| v.serial_info().cloned());
            let tunnel_source = src.read_with(cx, |v, _| v.tunnel_source_arc());
            // Share the source pane's command history so all split panes of
            // this tab see the same list in the History panel.
            let shared_history = src.read_with(cx, |v, _| v.command_history_arc());

            // Build the split-pane view. The host / overlay / shared
            // history are the same for every branch; only the backend, the
            // connection-info triple, and the tunnel source vary.
            let overlay_for_view = overlay.clone();
            let build_view =
                move |backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal>,
                      ssh_info: Option<SshConnectionInfo>,
                      telnet_info: Option<TelnetConnectionInfo>,
                      serial_info: Option<SerialConnectionInfo>,
                      tunnel_source: Option<Arc<dyn crabport_ssh::CrabPortTunnel>>,
                      cx: &mut Context<Self>| {
                    cx.new(|cx| {
                        TerminalView::with_backend_and_host_and_overlay_and_history(
                            backend,
                            80,
                            24,
                            host,
                            host_id,
                            overlay_for_view,
                            ssh_info,
                            telnet_info,
                            serial_info,
                            count,
                            Some(shared_history),
                            cx,
                        )
                        .with_tunnel_source_opt(tunnel_source)
                    })
                };

            if let Some(backend) = spawned_backend {
                // SSH channel / local PTY: build the view with the spawned backend.
                build_view(
                    backend,
                    ssh_info,
                    telnet_info,
                    serial_info,
                    tunnel_source,
                    cx,
                )
            } else if let Some(info) = telnet_info {
                // Telnet fallback: create a new connection.
                let overlay_cb = overlay.clone();
                let backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal> =
                    Arc::new(TelnetBackend::new(
                        info.clone(),
                        80,
                        24,
                        Arc::new(move |msg: String| {
                            overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
                        }),
                    ));
                build_view(backend, None, Some(info), None, None, cx)
            } else if let Some(info) = serial_info {
                // Serial fallback: create a new connection. Serial has no
                // channel multiplexing, so like Telnet we open a fresh
                // `SerialBackend` for the split pane.
                let overlay_cb = overlay.clone();
                let backend: Arc<dyn crabport_terminal::terminal::CrabPortTerminal> =
                    Arc::new(SerialBackend::new(
                        info.clone(),
                        Arc::new(move |msg: String| {
                            overlay_cb.lock().log(ConnectionLogLevel::Info, msg);
                        }),
                    ));
                build_view(backend, None, None, Some(info), None, cx)
            } else {
                // Ultimate fallback: fresh local PTY.
                cx.new(|cx| TerminalView::new(count, cx))
            }
        } else {
            cx.new(|cx| TerminalView::new(new_pane_id, cx))
        };

        // Each pane has an independent connection now, so only the pane
        // whose backend closed is affected. Weak handle avoids retaining
        // `CrabportApp` after the macOS window closes.
        self.wire_pane_backend_closed(&view, tab_id, new_pane_id, cx);
        // Sync the split tree's active pane when this pane receives keyboard
        // focus, so subsequent splits target the focused pane.
        self.register_pane_focus_callback(&view, cx);
        self.pane_views.insert(new_pane_id, view);
        if let Some(tree) = self.split_trees.get_mut(&tab_id) {
            tree.split_target(target_pane, dir, new_pane_id);
            // Sync terminal_views[tab_id] → the now-active pane's view so the
            // toolbar / panel logic keeps reading the focused pane.
            let active_pane = tree.active_pane;
            self.sync_active_pane_view(tab_id, active_pane);
        }
        // Move keyboard focus to the newly-created pane so the user can
        // immediately type into it, and its cursor renders solid. Done on
        // the next render (where a `&mut Window` is available) rather than
        // here because `split_active_pane` only has a `&mut Context<Self>`.
        self.focus_pane_next_frame(new_pane_id, cx);
    }

    /// The tab whose split tree contains `pane_id`, if any.
    fn tab_id_for_pane(&self, pane_id: u64) -> Option<u64> {
        self.split_trees
            .iter()
            .find(|(_, tree)| tree.root.find_pane(pane_id))
            .map(|(tab_id, _)| *tab_id)
    }

    /// Close the pane that owns the keyboard focus in the active terminal
    /// tab (⌘W, #89). [`Self::close_pane`] collapses the split, or closes
    /// the whole tab when the pane was the last one. A no-op on tabs with
    /// no split tree (Home, SFTP).
    pub fn close_focused_pane(&mut self, cx: &mut Context<Self>) {
        let tab_id = self.active_tab_id;
        let Some(tree) = self.split_trees.get(&tab_id) else {
            return;
        };
        let pane_id = tree.active_pane;
        self.close_pane(tab_id, pane_id, cx);
    }

    /// Close a single pane by pane id. If it was the last pane in the tab,
    /// the whole tab is closed (mirrors `close_tab`). Otherwise the split
    /// tree collapses and the active pane is updated.
    pub fn close_pane(&mut self, tab_id: u64, pane_id: u64, cx: &mut Context<Self>) {
        // Remove the pane's view from the registry + close its backend.
        if let Some(view) = self.pane_views.remove(&pane_id) {
            view.update(cx, |v, _cx| v.close());
        }
        // If the closed pane was the last focused one, drop the record so
        // `split_active_pane` falls back to the tree's active pane.
        if self.last_focused_pane == Some(pane_id) {
            self.last_focused_pane = None;
        }
        let Some(tree) = self.split_trees.remove(&tab_id) else {
            return;
        };
        match tree.remove_pane(pane_id) {
            // Tab is now empty → close it entirely.
            None => {
                self.close_tab(tab_id, cx);
            }
            Some(new_tree) => {
                self.split_trees.insert(tab_id, new_tree.clone());
                // Sync terminal_views[tab_id] → active pane.
                self.sync_active_pane_view(tab_id, new_tree.active_pane);
                // Move keyboard focus to the remaining active pane so the
                // user can keep typing without clicking another pane first.
                // Mirrors the split-pane path: set `pending_focus_pane` so
                // the next render (where `&mut Window` is available) grabs
                // focus, and track it as the last-focused pane.
                self.focus_pane_next_frame(new_tree.active_pane, cx);
            }
        }
    }

    /// Focus a specific pane within a tab (called when the user clicks a
    /// pane). Updates the split tree's active pane and syncs
    /// `terminal_views[tab_id]` so the toolbar / right-hand panel follows the
    /// focused pane. Keyboard focus is grabbed separately by the caller
    /// (which has a `&mut Window`).
    pub fn focus_pane(&mut self, tab_id: u64, pane_id: u64, cx: &mut Context<Self>) {
        if let Some(tree) = self.split_trees.get_mut(&tab_id) {
            if tree.root.find_pane(pane_id) {
                tree.active_pane = pane_id;
            }
        }
        // Record this as the last pane to have keyboard focus so
        // `split_active_pane` targets it even after focus moves to a
        // non-terminal element (e.g. the split toolbar button).
        self.last_focused_pane = Some(pane_id);
        self.sync_active_pane_view(tab_id, pane_id);
        cx.notify();
    }

    /// Update a split's divider ratio while dragging. `pane_id` identifies
    /// which side of the divider the drag is controlling (the leaf pane
    /// nearest the cursor).
    pub fn set_split_ratio(
        &mut self,
        tab_id: u64,
        pane_id: u64,
        ratio: f32,
        cx: &mut Context<Self>,
    ) {
        if let Some(tree) = self.split_trees.get_mut(&tab_id) {
            tree.set_ratio_for_child(pane_id, ratio);
        }
        cx.notify();
    }

    /// Mark `pane_id` as the active pane of whichever tab owns it, syncing
    /// `terminal_views[tab]` so the toolbar / right-hand panel follow keyboard
    /// focus. Called from a pane's `on_focused` callback when it receives
    /// keyboard focus (e.g. via Tab cycling or clicking), so that
    /// `split_active_pane` operates on the focused pane rather than just the
    /// last-clicked one.
    ///
    /// This is a no-op if no split tree contains `pane_id` (e.g. the pane was
    /// closed between focus being grabbed and this callback firing).
    pub fn sync_active_pane_from_focus(&mut self, pane_id: u64, cx: &mut Context<Self>) {
        let tab_id = self
            .split_trees
            .iter()
            .find(|(_, tree)| tree.root.find_pane(pane_id))
            .map(|(t, _)| *t);
        let Some(tab_id) = tab_id else {
            return;
        };
        // Record this as the last pane to have keyboard focus so
        // `split_active_pane` can target it even after focus moves to a
        // non-terminal element (e.g. the split toolbar button).
        self.last_focused_pane = Some(pane_id);
        // Avoid redundant work / notify if the pane is already active.
        let already_active = self
            .split_trees
            .get(&tab_id)
            .is_some_and(|t| t.active_pane == pane_id);
        if already_active {
            return;
        }
        if let Some(tree) = self.split_trees.get_mut(&tab_id) {
            tree.active_pane = pane_id;
        }
        self.sync_active_pane_view(tab_id, pane_id);
        cx.notify();
    }

    /// Show the terminal pane's right-click context menu (Copy / Paste /
    /// Clear selection / Split / Clear screen) at `pos`. The menu is scoped
    /// to `pane_id`'s view so Copy/Paste operate on the right terminal
    /// even in a split layout.
    ///
    /// The menu uses the global `ContextMenuController` (owned by
    /// `AppCtx`) and is non-sticky — clicking an item both invokes the
    /// action and dismisses the menu, matching the conventional context
    /// menu UX.
    pub fn show_terminal_context_menu(
        &mut self,
        pane_id: u64,
        pos: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        use crate::components::context_menu::{ContextMenuItem, ContextMenuState};
        use crate::views::terminal::split::SplitDir;
        // `pane_id` here is actually `TerminalView::count`, which is the
        // `id` passed to `TerminalView::new`. For the primary pane of a
        // terminal tab, `add_tab` / `add_ssh_tab` / `add_telnet_tab` pass
        // the *tab_id*; for split panes, `split_active_pane` passes the
        // real pane_id. So we look up the view in both maps: first
        // `pane_views` (split panes), then `terminal_views` (primary pane
        // of a non-split terminal tab, keyed by tab_id).
        let view = self
            .pane_views
            .get(&pane_id)
            .cloned()
            .or_else(|| self.terminal_views.get(&pane_id).cloned());
        let Some(view) = view else {
            return;
        };
        let has_sel = view.read_with(cx, |v, _| v.has_selection());
        // Read the view's `on_split_request` callback so we can invoke it
        // from the Split menu items. Cloning the `Option<Rc<...>>` is
        // cheap.
        let split_cb = view.read_with(cx, |v, _| v.on_split_request_cb());
        // Find the real pane_id (the key in `pane_views`) for this view,
        // so we can tell `split_active_pane` to split THIS pane, not
        // whatever `last_focused_pane` happens to point at. The primary
        // pane of a terminal tab is also in `pane_views` (via
        // `init_split_for_tab`), so a single entity-equality scan covers
        // both primary and split panes.
        let real_pane_id = self.resolve_pane_id(view.entity_id());
        if let Some(pid) = real_pane_id {
            self.last_focused_pane = Some(pid);
        }
        let cm = self.app_ctx.context_menu.clone();

        let view_for_copy = view.clone();
        let view_for_paste = view.clone();
        let view_for_clear = view.clone();
        let view_for_clear_screen = view.clone();
        let view_for_reset = view.clone();
        let split_cb_for_right = split_cb.clone();
        let split_cb_for_down = split_cb.clone();

        let mut items: Vec<ContextMenuItem> = Vec::with_capacity(8);

        // Copy — disabled when there's no selection so the user gets
        // visual feedback that the action isn't available.
        items.push(
            ContextMenuItem::new(t!("menu.copy").to_string(), move |_w, cx| {
                let _ = view_for_copy.update(cx, |v, cx| v.trigger_copy(cx));
            })
            .disabled(!has_sel),
        );

        // Paste — always available; the platform clipboard is the source.
        // This item (or the conditional Clear selection below it) carries the
        // divider that separates clipboard actions from pane-management
        // actions. We attach the divider to the *last* clipboard item rather
        // than inserting a dummy empty item, because a dummy item would
        // render as a visible disabled row (the "blank item" bug).
        let mut last_clipboard_idx = items.len();
        items.push(ContextMenuItem::new(
            t!("menu.paste").to_string(),
            move |_w, cx| {
                let _ = view_for_paste.update(cx, |v, cx| v.trigger_paste(cx));
            },
        ));

        // Clear selection — only meaningful when there is one.
        if has_sel {
            last_clipboard_idx = items.len();
            items.push(ContextMenuItem::new(
                t!("menu.clear_selection").to_string(),
                move |_w, cx| {
                    let _ = view_for_clear.update(cx, |v, cx| {
                        v.clear_selection();
                        cx.notify();
                    });
                },
            ));
        }

        // Attach the divider to the last clipboard item so the next group
        // (split + clear) is visually separated.
        if let Some(item) = items.get_mut(last_clipboard_idx) {
            item.divider_after = true;
        }

        // Split Right / Split Down — invoke the view's `on_split_request`
        // callback, which the app wires to `split_active_pane`. This
        // matches the keyboard-shortcut path.
        items.push(ContextMenuItem::new(
            t!("terminal.split_right").to_string(),
            move |_w, cx| {
                if let Some(cb) = &split_cb_for_right {
                    cb(SplitDir::Vertical, cx);
                }
            },
        ));
        items.push(ContextMenuItem::new(
            t!("terminal.split_down").to_string(),
            move |_w, cx| {
                if let Some(cb) = &split_cb_for_down {
                    cb(SplitDir::Horizontal, cx);
                }
            },
        ));

        // Close Pane / Detach Pane / Sync Input — only offered when the tab
        // has multiple panes.
        if let Some(pane_id) = real_pane_id
            && let Some(pane_tab_id) = self.tab_id_for_pane(pane_id)
            && let Some(tree) = self.split_trees.get(&pane_tab_id)
            && tree.root.find_pane(pane_id)
        {
            let app_for_connect = cx.entity().downgrade();
            items.push(ContextMenuItem::new(
                t!("terminal.split_connect").to_string(),
                move |w, cx| {
                    let _ = app_for_connect.update(cx, |app, cx| {
                        app.open_split_host_selector(pane_tab_id, pane_id, SplitDir::Vertical, w, cx);
                    });
                },
            ));

            if tree.root.pane_ids().len() > 1 {
                let app_for_detach = cx.entity().downgrade();
                items.push(ContextMenuItem::new(
                    t!("terminal.detach_pane").to_string(),
                    move |_w, cx| {
                        let _ = app_for_detach.update(cx, |app, cx| {
                            app.detach_pane_to_tab(pane_tab_id, pane_id, cx);
                        });
                    },
                ));

                let app_for_sync = cx.entity().downgrade();
                let sync_label = if tree.sync_input {
                    format!("✓ {}", t!("terminal.sync_input"))
                } else {
                    t!("terminal.sync_input").to_string()
                };
                items.push(ContextMenuItem::new(sync_label, move |_w, cx| {
                    let _ = app_for_sync.update(cx, |app, cx| {
                        app.toggle_sync_input(pane_tab_id, cx);
                    });
                }));

                let app_for_close = cx.entity().downgrade();
                items.push(ContextMenuItem::new(
                    t!("terminal.close_pane").to_string(),
                    move |_w, cx| {
                        let _ = app_for_close.update(cx, |app, cx| {
                            app.close_pane(pane_tab_id, pane_id, cx);
                        });
                    },
                ));
            }
        }

        // Clear Screen — erases the visible terminal display but keeps
        // scrollback. Equivalent to the `clear` shell command.
        items.push(ContextMenuItem::new(
            t!("menu.clear_screen").to_string(),
            move |_w, cx| {
                let _ = view_for_clear_screen.update(cx, |v, cx| {
                    v.clear_screen();
                    cx.notify();
                });
            },
        ));

        // Reset Terminal — full RIS reset, clears scrollback too.
        items.push(ContextMenuItem::new(
            t!("menu.reset_terminal").to_string(),
            move |_w, cx| {
                let _ = view_for_reset.update(cx, |v, cx| {
                    v.reset_terminal();
                    cx.notify();
                });
            },
        ));

        cm.update(cx, |c, cx| {
            c.show(
                ContextMenuState {
                    position: pos,
                    items,
                    ..ContextMenuState::default()
                },
                cx,
            );
        });
    }

    /// Open the host selector overlay so the user can pick any saved host
    /// (SSH / Telnet / Serial) or Local Terminal to connect directly into a
    /// new split pane alongside `target_pane`.
    pub fn open_split_host_selector(
        &mut self,
        tab_id: u64,
        target_pane: u64,
        dir: SplitDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .split_trees
            .get(&tab_id)
            .is_some_and(|t| t.root.find_pane(target_pane))
        {
            return;
        }
        self.split_host_target = Some((tab_id, target_pane, dir));

        let selector = self.split_host_selector.get_or_insert_with(|| {
            let app_for_close = cx.entity().downgrade();
            let app_for_select = cx.entity().downgrade();
            cx.new(|cx| {
                let mut overlay =
                    crate::components::host_selector::HostSelectorOverlay::new(window, cx)
                        .allow_all_kinds(true)
                        .id_prefix("split-host-selector");
                overlay.set_on_close(move |_w, cx| {
                    let _ = app_for_close.update(cx, |app, cx| {
                        app.split_host_target = None;
                        if let Some(sel) = app.split_host_selector.clone() {
                            sel.update(cx, |s, cx| s.close(cx));
                        }
                        cx.notify();
                    });
                });
                overlay.set_on_select(move |host_id, _w, cx| {
                    let _ = app_for_select.update(cx, |app, cx| {
                        if let Some(sel) = app.split_host_selector.clone() {
                            sel.update(cx, |s, cx| s.close(cx));
                        }
                        if let Some((tab_id, target_pane, dir)) = app.split_host_target.take() {
                            app.split_pane_with_host(tab_id, target_pane, dir, host_id, cx);
                        }
                    });
                });
                overlay
            })
        });

        let mut sorted_hosts = self.hosts.clone();
        sorted_hosts.sort_by(|a, b| {
            b.favorite
                .cmp(&a.favorite)
                .then_with(|| b.last_login.cmp(&a.last_login))
        });
        selector.update(cx, |s, cx| {
            s.set_hosts(sorted_hosts);
            s.open(window, cx);
        });
        cx.notify();
    }

    /// Connect a new terminal (`None` = local shell, `Some(host_id)` = saved
    /// SSH/Telnet/Serial host) and immediately splice it into `tab_id` next to
    /// `target_pane`. Reuses `connect_to_host` / `add_tab` so all credential,
    /// jump-host, proxy, TOFU host-key, SFTP, and history wiring is identical.
    pub fn split_pane_with_host(
        &mut self,
        tab_id: u64,
        target_pane: u64,
        dir: SplitDir,
        host_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .split_trees
            .get(&tab_id)
            .is_some_and(|t| t.root.find_pane(target_pane))
        {
            return;
        }
        let new_tab_id = match host_id {
            Some(hid) => self.connect_to_host(hid, cx),
            None => Some(self.add_tab(cx)),
        };
        let Some(new_tab_id) = new_tab_id else {
            return;
        };
        self.merge_tab_into_pane(new_tab_id, tab_id, target_pane, dir, cx);
    }

    /// Merge all panes of `source_tab_id` into `target_tab_id` (splitting
    /// `target_tab_id`'s active pane in `dir`).
    pub fn merge_tab_into(
        &mut self,
        source_tab_id: u64,
        target_tab_id: u64,
        dir: SplitDir,
        cx: &mut Context<Self>,
    ) {
        if source_tab_id == target_tab_id {
            return;
        }
        let Some(target_pane) = self.split_trees.get(&target_tab_id).map(|t| t.active_pane) else {
            return;
        };
        self.merge_tab_into_pane(source_tab_id, target_tab_id, target_pane, dir, cx);
    }

    /// Splice `source_tab_id`'s entire split subtree into `target_tab_id`
    /// beside `target_pane`, removing `source_tab_id` from the tab bar.
    pub fn merge_tab_into_pane(
        &mut self,
        source_tab_id: u64,
        target_tab_id: u64,
        target_pane: u64,
        dir: SplitDir,
        cx: &mut Context<Self>,
    ) {
        let side = match dir {
            SplitDir::Vertical => SplitSide::Right,
            SplitDir::Horizontal => SplitSide::Bottom,
        };
        self.merge_tab_into_pane_at(source_tab_id, target_tab_id, target_pane, side, cx);
    }

    /// Splice `source_tab_id`'s entire split subtree onto a specific edge
    /// (`Left` / `Right` / `Top` / `Bottom`) of `target_pane` inside
    /// `target_tab_id`, removing `source_tab_id` from the tab bar.
    pub fn merge_tab_into_pane_at(
        &mut self,
        source_tab_id: u64,
        target_tab_id: u64,
        target_pane: u64,
        side: SplitSide,
        cx: &mut Context<Self>,
    ) {
        if source_tab_id == target_tab_id {
            return;
        }
        if !self.split_trees.contains_key(&source_tab_id)
            || !self
                .split_trees
                .get(&target_tab_id)
                .is_some_and(|t| t.root.find_pane(target_pane))
        {
            return;
        }
        let Some(source_tree) = self.split_trees.remove(&source_tab_id) else {
            return;
        };

        // Clean up source tab's UI chrome & tab-level state (its panes stay alive).
        let tab_btn_id = ElementId::Name(format!("tab-{}", source_tab_id).into());
        let tab_wrapper_id = ElementId::Name(format!("tab-wrapper-{}", source_tab_id).into());
        Button::cleanup_animation(&tab_btn_id, true);
        gpui_animation::reset_transition(&tab_wrapper_id);

        self.terminal_views.remove(&source_tab_id);
        self.panel_active_tab.remove(&source_tab_id);
        self.panel_open.remove(&source_tab_id);
        self.ai_panels.remove(&source_tab_id);
        self.tabs.retain(|t| t.id != source_tab_id);

        let moved_pane_ids = source_tree.pane_ids();
        let focus_pane = source_tree.active_pane;
        for pid in &moved_pane_ids {
            if let Some(view) = self.pane_views.get(pid).cloned() {
                self.wire_pane_backend_closed(&view, target_tab_id, *pid, cx);
            }
        }

        if let Some(target_tree) = self.split_trees.get_mut(&target_tab_id) {
            target_tree.splice_subtree_at(target_pane, side, source_tree.root, focus_pane);
        }

        self.active_tab_id = target_tab_id;
        self.sync_active_pane_view(target_tab_id, focus_pane);
        self.focus_pane_next_frame(focus_pane, cx);
    }

    /// Move a non-Home tab (`tab_id`) to `target_non_home_index` among the
    /// non-Home tabs, keeping Home pinned at the front of `self.tabs`.
    pub fn reorder_tab(
        &mut self,
        tab_id: u64,
        target_non_home_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(from_idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        if self.tabs[from_idx].kind == TabKind::Home {
            return;
        }
        let moved = self.tabs.remove(from_idx);
        let mut non_home_seen = 0usize;
        let mut insert_at = self.tabs.len();
        for (idx, t) in self.tabs.iter().enumerate() {
            if t.kind == TabKind::Home {
                continue;
            }
            if non_home_seen == target_non_home_index {
                insert_at = idx;
                break;
            }
            non_home_seen += 1;
        }
        self.tabs.insert(insert_at, moved);
        if insert_at != from_idx {
            cx.notify();
        }
    }

    /// Detach `pane_id` from a multi-pane tab (`tab_id`) into its own
    /// standalone terminal tab, keeping the live terminal session intact.
    pub fn detach_pane_to_tab(&mut self, tab_id: u64, pane_id: u64, cx: &mut Context<Self>) {
        self.detach_pane_to_tab_at(tab_id, pane_id, None, cx);
    }

    /// Like [`Self::detach_pane_to_tab`], optionally placing the newly detached
    /// tab at `target_non_home_index` among the non-Home tabs (e.g. when a
    /// pane's drag handle is dropped onto a specific slot in the top tab bar).
    pub fn detach_pane_to_tab_at(
        &mut self,
        tab_id: u64,
        pane_id: u64,
        target_non_home_index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let can_detach = self
            .split_trees
            .get(&tab_id)
            .is_some_and(|t| t.root.find_pane(pane_id) && t.pane_ids().len() > 1);
        if !can_detach {
            return;
        }
        let Some(view) = self.pane_views.get(&pane_id).cloned() else {
            return;
        };
        let Some(old_tree) = self.split_trees.remove(&tab_id) else {
            return;
        };
        let Some(remaining_tree) = old_tree.remove_pane(pane_id) else {
            return;
        };
        let remaining_active = remaining_tree.active_pane;
        self.split_trees.insert(tab_id, remaining_tree);
        self.sync_active_pane_view(tab_id, remaining_active);

        let remote_host = view.read_with(cx, |v, _| v.remote_host().to_string());
        let is_remote = !remote_host.is_empty();
        let title = if is_remote {
            remote_host
        } else {
            t!("terminal.local_label").to_string()
        };
        let new_tab_id = self.push_tab(title, is_remote);
        if let Some(idx) = target_non_home_index {
            self.reorder_tab(new_tab_id, idx, cx);
        }
        self.split_trees
            .insert(new_tab_id, SplitTree::single(pane_id));
        self.terminal_views.insert(new_tab_id, view.clone());
        self.wire_pane_backend_closed(&view, new_tab_id, pane_id, cx);

        self.active_tab_id = new_tab_id;
        self.focus_pane_next_frame(pane_id, cx);
    }

    /// Rearrange `source_pane_id` (from `source_tab_id`) onto `side`
    /// (`Left` / `Right` / `Top` / `Bottom`) of `target_pane_id` inside
    /// `target_tab_id`. Handles both in-tab pane reordering and cross-tab
    /// pane moves cleanly.
    pub fn move_pane_to(
        &mut self,
        source_tab_id: u64,
        source_pane_id: u64,
        target_tab_id: u64,
        target_pane_id: u64,
        side: SplitSide,
        cx: &mut Context<Self>,
    ) {
        if source_tab_id == target_tab_id {
            if let Some(tree) = self.split_trees.get_mut(&target_tab_id) {
                if tree.move_pane(source_pane_id, target_pane_id, side) {
                    self.sync_active_pane_view(target_tab_id, source_pane_id);
                    self.focus_pane_next_frame(source_pane_id, cx);
                }
            }
            return;
        }
        // Cross-tab single-pane move: detach from source tab and splice into target.
        let Some(view) = self.pane_views.get(&source_pane_id).cloned() else {
            return;
        };
        if !self
            .split_trees
            .get(&target_tab_id)
            .is_some_and(|t| t.root.find_pane(target_pane_id))
        {
            return;
        }
        if let Some(old_tree) = self.split_trees.remove(&source_tab_id) {
            if let Some(remaining) = old_tree.remove_pane(source_pane_id) {
                let remaining_active = remaining.active_pane;
                self.split_trees.insert(source_tab_id, remaining);
                self.sync_active_pane_view(source_tab_id, remaining_active);
            } else {
                // Source tab became empty — remove its chrome cleanly.
                let tab_btn_id = ElementId::Name(format!("tab-{}", source_tab_id).into());
                let tab_wrapper_id =
                    ElementId::Name(format!("tab-wrapper-{}", source_tab_id).into());
                Button::cleanup_animation(&tab_btn_id, true);
                gpui_animation::reset_transition(&tab_wrapper_id);
                self.terminal_views.remove(&source_tab_id);
                self.panel_active_tab.remove(&source_tab_id);
                self.panel_open.remove(&source_tab_id);
                self.ai_panels.remove(&source_tab_id);
                self.tabs.retain(|t| t.id != source_tab_id);
            }
        }
        self.wire_pane_backend_closed(&view, target_tab_id, source_pane_id, cx);
        if let Some(target_tree) = self.split_trees.get_mut(&target_tab_id) {
            target_tree.splice_subtree_at(
                target_pane_id,
                side,
                crate::views::terminal::split::SplitNode::Pane(source_pane_id),
                source_pane_id,
            );
        }
        self.active_tab_id = target_tab_id;
        self.sync_active_pane_view(target_tab_id, source_pane_id);
        self.focus_pane_next_frame(source_pane_id, cx);
    }

    /// Toggle tab-scoped sync input (broadcast keyboard / IME / paste input
    /// across all panes in `tab_id`). Only enabled when the tab has 2+ panes.
    pub fn toggle_sync_input(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(tree) = self.split_trees.get_mut(&tab_id) {
            if tree.pane_ids().len() > 1 {
                tree.sync_input = !tree.sync_input;
                cx.notify();
            } else if tree.sync_input {
                tree.sync_input = false;
                cx.notify();
            }
        }
    }

    /// Broadcast user-originated input bytes from `source_view_id` to all
    /// sibling panes in the same tab when that tab has `sync_input == true`.
    pub fn broadcast_user_input(
        &self,
        source_view_id: EntityId,
        bytes: &[u8],
        cx: &mut App,
    ) {
        if bytes.is_empty() {
            return;
        }
        let Some(source_pane_id) = self.resolve_pane_id(source_view_id) else {
            return;
        };
        let Some(tab_id) = self.tab_id_for_pane(source_pane_id) else {
            return;
        };
        let Some(tree) = self.split_trees.get(&tab_id) else {
            return;
        };
        if !tree.sync_input {
            return;
        }
        let targets: Vec<Entity<TerminalView>> = tree
            .pane_ids()
            .into_iter()
            .filter(|&pid| pid != source_pane_id)
            .filter_map(|pid| self.pane_views.get(&pid).cloned())
            .collect();
        for target in targets {
            target.update(cx, |v, cx| v.write_synced_bytes(bytes, cx));
        }
    }

    /// Broadcast a Blocks mode composer draft or clear action to sibling panes
    /// in the same tab when `sync_input` is enabled.
    pub fn broadcast_blocks_sync(
        &self,
        source_view_id: EntityId,
        msg: &crate::views::terminal::blocks::BlockSyncMsg,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(source_pane_id) = self.resolve_pane_id(source_view_id) else {
            return;
        };
        let Some(tab_id) = self.tab_id_for_pane(source_pane_id) else {
            return;
        };
        let Some(tree) = self.split_trees.get(&tab_id) else {
            return;
        };
        if !tree.sync_input {
            return;
        }
        let targets: Vec<Entity<TerminalView>> = tree
            .pane_ids()
            .into_iter()
            .filter(|&pid| pid != source_pane_id)
            .filter_map(|pid| self.pane_views.get(&pid).cloned())
            .collect();
        for target in targets {
            target.update(cx, |v, cx| v.apply_synced_blocks_msg(msg, window, cx));
        }
    }

    /// Show right-click context menu on a terminal tab chip in the tab bar.
    pub fn show_tab_context_menu(
        &mut self,
        tab_id: u64,
        pos: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        use crate::components::context_menu::{ContextMenuItem, ContextMenuState};

        if !self.split_trees.contains_key(&tab_id) {
            return;
        }
        let mut items: Vec<ContextMenuItem> = Vec::new();
        let active_tab_id = self.active_tab_id;
        if active_tab_id != tab_id && self.split_trees.contains_key(&active_tab_id) {
            let app_for_merge = cx.entity().downgrade();
            items.push(ContextMenuItem::new(
                t!("terminal.merge_into_active").to_string(),
                move |_w, cx| {
                    let _ = app_for_merge.update(cx, |app, cx| {
                        app.merge_tab_into(tab_id, active_tab_id, SplitDir::Vertical, cx);
                    });
                },
            ));
        }
        if let Some(active_pane) = self.split_trees.get(&tab_id).map(|t| t.active_pane) {
            let app_for_connect = cx.entity().downgrade();
            items.push(ContextMenuItem::new(
                t!("terminal.split_connect").to_string(),
                move |w, cx| {
                    let _ = app_for_connect.update(cx, |app, cx| {
                        app.activate_tab(tab_id);
                        app.open_split_host_selector(tab_id, active_pane, SplitDir::Vertical, w, cx);
                    });
                },
            ));
        }
        if items.is_empty() {
            return;
        }
        let cm = self.app_ctx.context_menu.clone();
        cm.update(cx, |c, cx| {
            c.show(
                ContextMenuState {
                    position: pos,
                    items,
                    ..ContextMenuState::default()
                },
                cx,
            );
        });
    }

    /// Wire a freshly-created pane's `on_focused` callback so that when it
    /// receives keyboard focus the app marks it as the active pane of its
    /// tab. Used by `add_tab` / `add_ssh_tab` / `add_telnet_tab` /
    /// `split_active_pane`.
    fn register_pane_focus_callback(
        &mut self,
        view: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        let app_handle = cx.entity().downgrade();
        let app_handle2 = cx.entity().downgrade();
        let app_handle3 = cx.entity().downgrade();
        let app_handle4 = cx.entity().downgrade();
        let app_handle5 = cx.entity().downgrade();
        let app_handle7 = cx.entity().downgrade();
        let view_id_for_focus = view.entity_id();
        let view_id_for_ctx = view.entity_id();
        let view_id_for_input = view.entity_id();
        let view_id_for_agent = view.entity_id();
        view.update(cx, |v, _cx| {
            v.set_on_focused(move |pane_id, cx| {
                let _ = app_handle.update(cx, |app, cx| {
                    let real_pane_id = app.resolve_pane_id(view_id_for_focus).unwrap_or(pane_id);
                    app.sync_active_pane_from_focus(real_pane_id, cx);
                });
            });
            v.set_on_split_request(move |dir, cx| {
                // Defer the split so it doesn't run while TerminalView is
                // still being updated (the on_action handler holds a borrow
                // on the entity). split_active_pane reads/writes pane_views
                // and other entities, which would re-enter the borrow.
                let h = app_handle2.clone();
                cx.defer(move |cx| {
                    let _ = h.update(cx, |app, cx| {
                        app.split_active_pane(dir, cx);
                    });
                });
            });
            v.set_on_close_request(move |cx| {
                // Defer like the split callback: close_pane touches
                // pane_views / split_trees and other entities, which would
                // re-enter the borrow held by the on_action handler.
                let h = app_handle4.clone();
                cx.defer(move |cx| {
                    let _ = h.update(cx, |app, cx| {
                        app.close_focused_pane(cx);
                    });
                });
            });
            let app_handle6 = app_handle5.clone();
            v.set_on_user_input(move |bytes, cx| {
                let bytes_owned = bytes.to_vec();
                let h = app_handle5.clone();
                cx.defer(move |cx| {
                    let _ = h.update(cx, |app, cx| {
                        app.broadcast_user_input(view_id_for_input, &bytes_owned, cx);
                    });
                });
            });
            v.set_on_blocks_sync(move |msg, window, cx| {
                let h = app_handle6.clone();
                window.defer(cx, move |window, cx| {
                    let _ = h.update(cx, |app, cx| {
                        app.broadcast_blocks_sync(view_id_for_input, &msg, window, cx);
                    });
                });
            });
            v.set_ai_session_factory(move |cx| {
                app_handle7
                    .update(cx, |app, cx| {
                        let pane_id = app.resolve_pane_id(view_id_for_agent)?;
                        let tab_id = app.tab_id_for_pane(pane_id)?;
                        Some(app.make_ai_session_for_tab(tab_id, cx))
                    })
                    .ok()
                    .flatten()
            });
            // Right-click inside the terminal pane surfaces a
            // Copy/Paste/Select-All context menu. Resolve the real pane_id
            // (the key in `pane_views`) by entity id so the menu actions
            // target THIS pane, not whatever pane `terminal_views[tab_id]`
            // happens to point at (which is the active pane, possibly a
            // different split).
            v.set_on_context_menu(move |_pane_id, pos, cx| {
                let _ = app_handle3.update(cx, |app, cx| {
                    let real_pane_id = app.resolve_pane_id(view_id_for_ctx).unwrap_or(_pane_id);
                    app.show_terminal_context_menu(real_pane_id, pos, cx);
                });
            });
        });
    }

    /// Re-wire all live terminal pane callbacks and parked AI panels onto this
    /// freshly created `CrabportApp` instance after restoring from macOS
    /// background parking, and resume their UI repaint pumps.
    pub(crate) fn rebind_restored_terminals(&mut self, cx: &mut Context<Self>) {
        let mut entries: Vec<(u64, u64, Entity<TerminalView>, bool)> = Vec::new();
        let mut active_panes: Vec<(u64, u64)> = Vec::new();
        for (&tab_id, tree) in &self.split_trees {
            active_panes.push((tab_id, tree.active_pane));
            let ids = tree.pane_ids();
            let is_single = ids.len() == 1;
            for pane_id in ids {
                if let Some(view) = self.pane_views.get(&pane_id) {
                    entries.push((tab_id, pane_id, view.clone(), is_single));
                }
            }
        }

        // Ensure `terminal_views[tab_id]` is always aligned with each split
        // tree's active pane after restore (in case a pane exited while parked).
        for (tab_id, active_pane) in active_panes {
            self.sync_active_pane_view(tab_id, active_pane);
        }

        for (tab_id, pane_id, view, is_single) in entries {
            view.update(cx, |v, _| v.resume_from_background());
            let allow_sftp = view.read_with(cx, |v, _| v.allow_sftp());
            self.wire_pane_backend_closed(&view, tab_id, pane_id, cx);
            if is_single {
                self.register_cwd_changed_callback(&view, cx);
            }
            if allow_sftp {
                self.wire_sftp_transfer_toasts(&view, cx);
            }
            self.register_pane_focus_callback(&view, cx);
            if view.read_with(cx, |v, _| v.has_block_agents()) {
                let session = self.make_ai_session_for_tab(tab_id, cx);
                view.update(cx, |v, cx| v.rebind_block_agents(session, cx));
            }
        }

        // Rebind every parked `AiPanel` to the new `CrabportApp` handle and
        // spawn a fresh registry-command drain task (the old app entity was
        // dropped when the macOS window closed to background).
        let ai_entries: Vec<(u64, Entity<crate::views::panel::ai::AiPanel>)> = self
            .ai_panels
            .iter()
            .map(|(&tab_id, panel)| (tab_id, panel.clone()))
            .collect();
        for (_tab_id, panel) in ai_entries {
            let (registry_commands, command_rx) = async_channel::unbounded();
            let app = cx.entity().downgrade();
            let app_for_session = app.clone();
            cx.spawn(async move |_this, cx| {
                use crate::views::panel::ai::RegistryCommand;
                while let Ok(command) = command_rx.recv().await {
                    let _ = app.update(cx, |app, cx| match command {
                        RegistryCommand::Open { config_id, tab_id } => {
                            app.start_tunnel_borrowed(config_id, tab_id, cx)
                        }
                        RegistryCommand::Close(config_id) => app.stop_tunnel(config_id, cx),
                        RegistryCommand::Delete(config_id) => app.remove_tunnel(config_id, cx),
                    });
                }
            })
            .detach();
            panel.update(cx, |p, _| p.rebind_app(app_for_session, registry_commands));
        }
    }

    /// Wire a freshly-created pane's `on_cwd_changed` callback so that when
    /// the foreground process changes (cwd and/or process name), the tab
    /// title updates to reflect it. Used by `add_tab` / `add_ssh_tab` /
    /// `add_telnet_tab`. Split panes don't register this — the tab title
    /// follows the *primary* pane's process, not whichever split the user
    /// is currently in.
    fn register_cwd_changed_callback(
        &mut self,
        view: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        let app_handle = cx.entity().downgrade();
        view.update(cx, |v, _cx| {
            v.set_on_cwd_changed(move |tab_id, path, process_name, cx| {
                let _ = app_handle.update(cx, |app, cx| {
                    if let Some(tab) = app.tabs.iter_mut().find(|t| t.id == tab_id) {
                        let new_title = tab_title_from_process(&path, &process_name);
                        if tab.title != new_title {
                            tab.title = new_title;
                            cx.notify();
                        }
                    }
                });
            });
        });
    }

    /// Begin a divider drag for the split whose first child is `pane_id`.
    /// `bounds` is the split container's pixel rect, captured at drag start
    /// so subsequent mouse moves can convert cursor → ratio.
    pub fn begin_split_drag(
        &mut self,
        tab_id: u64,
        pane_id: u64,
        dir: crate::views::terminal::split::SplitDir,
        bounds: gpui::Bounds<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let (origin, extent) = match dir {
            crate::views::terminal::split::SplitDir::Vertical => {
                (f32::from(bounds.origin.x), f32::from(bounds.size.width))
            }
            crate::views::terminal::split::SplitDir::Horizontal => {
                (f32::from(bounds.origin.y), f32::from(bounds.size.height))
            }
        };
        if extent <= 0.0 {
            return;
        }
        self.split_drag = Some(crate::views::terminal::split::SplitDrag {
            tab_id,
            pane_id,
            dir,
            origin,
            extent,
        });
        cx.notify();
    }

    /// Update the active drag's ratio from a window-space cursor position.
    pub fn update_split_drag(&mut self, cursor: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.split_drag.clone() else {
            return;
        };
        let pos = match drag.dir {
            crate::views::terminal::split::SplitDir::Vertical => f32::from(cursor.x),
            crate::views::terminal::split::SplitDir::Horizontal => f32::from(cursor.y),
        };
        let ratio = ((pos - drag.origin) / drag.extent).clamp(0.05, 0.95);
        self.set_split_ratio(drag.tab_id, drag.pane_id, ratio, cx);
    }

    /// End the active drag (mouse up).
    pub fn end_split_drag(&mut self, cx: &mut Context<Self>) {
        if self.split_drag.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_command(
        &mut self,
        _: &ToggleCommand,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cmd = self.app_ctx.command_palette.clone();
        let was_open = cmd.read(cx).open;
        cmd.update(cx, |cmd, cx| {
            if was_open {
                cmd.close(cx);
            } else {
                cmd.open(_window, cx);
            }
        });
        cx.notify();
    }

    /// Toggle the right-hand panel's visibility for the active terminal tab.
    /// The actual show/hide animation is driven by `gpui-animation`'s
    /// `with_transition` in `render_panel` — this just flips a per-tab bool
    /// and notifies, so the panel slides in/out smoothly rather than
    /// vanishing instantly.
    ///
    /// `None` means the user hasn't toggled this tab yet, so we fall back
    /// to the configured default (`appearance.terminal.expand_panel_on_connect`).
    /// Once toggled, the per-tab value wins so the user's explicit choice
    /// sticks for that tab regardless of the global setting.
    pub fn toggle_right_panel(&mut self, tab_id: u64, currently_shown: bool, cx: &mut Context<Self>) {
        // Drive the new state from what the user actually sees (`currently_shown`)
        // so a single click on an inactive-looking button always opens the panel
        // even if an earlier transient gate hid it while `panel_open` was true.
        self.panel_open.insert(tab_id, !currently_shown);
        cx.notify();
    }
}

/// Build a tab title from a cwd path + command line:
/// `<cwd目录名> — <command>`. The command is the process name
/// plus its arguments (e.g. `ssh root@192.168.30.1`). Examples:
/// - `/Users/weed/Downloads` + `zsh` → `Downloads — zsh`
/// - `/Users/weed/Downloads` + `ssh root@192.168.30.1` → `Downloads — ssh root@192.168.30.1`
/// - `/` + `zsh` → `/ — zsh`
fn tab_title_from_process(path: &std::path::Path, command: &str) -> String {
    let dir_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        // Root path `/` has no file_name — fall back to the path itself.
        .unwrap_or_else(|| path.display().to_string());
    format!("{} — {}", dir_name, command)
}

/// Return the basename of the current shell (e.g. `zsh`, `bash`), or
/// `None` if it can't be determined. Used only as the initial tab title
/// guess before the `ProcessWatcher` reports the actual foreground
/// process.
fn shell_basename() -> Option<String> {
    #[cfg(unix)]
    {
        std::env::var("SHELL").ok().and_then(|s| {
            std::path::Path::new(&s)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
    }
    #[cfg(windows)]
    {
        // Cached process-wide so subsequent local tabs don't re-stat PATH.
        static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        CACHED
            .get_or_init(|| {
                // Mirror `default_shell()`'s cascade without spawning
                // `where.exe` on the UI thread. Check fixed well-known paths
                // plus a fast PATH check for `pwsh.exe`.
                if which_executable_on_path("pwsh.exe").is_some() {
                    Some("pwsh".to_string())
                } else if std::path::Path::new(
                    r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
                )
                .is_file()
                {
                    Some("powershell".to_string())
                } else if std::path::Path::new(r"C:\Windows\System32\cmd.exe").is_file() {
                    Some("cmd".to_string())
                } else {
                    None
                }
            })
            .clone()
    }
}

/// PATHEXT-aware PATH walk — returns `Some(())` if `program` resolves on
/// `PATH` (or is an absolute path that exists), `None` otherwise. When
/// `program` already carries an extension (e.g. `"pwsh.exe"`), we check it
/// directly instead of appending every `PATHEXT` entry (which previously
/// produced hundreds of fruitless `pwsh.exe.COM` / `pwsh.exe.EXE` stats on
/// the UI thread).
#[cfg(windows)]
fn which_executable_on_path(program: &str) -> Option<()> {
    if program.contains('\\') || program.contains('/') {
        return std::path::Path::new(program).is_file().then_some(());
    }
    let path = std::env::var("PATH").ok()?;
    let has_ext = std::path::Path::new(program).extension().is_some();
    if has_ext {
        for dir in path.split(';').filter(|d| !d.is_empty()) {
            if std::path::Path::new(dir).join(program).is_file() {
                return Some(());
            }
        }
        return None;
    }
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE".to_string());
    for dir in path.split(';').filter(|d| !d.is_empty()) {
        for ext in pathext.split(';').filter(|e| !e.is_empty()) {
            let candidate = std::path::Path::new(dir).join(format!("{}{}", program, ext));
            if candidate.is_file() {
                return Some(());
            }
        }
    }
    None
}
