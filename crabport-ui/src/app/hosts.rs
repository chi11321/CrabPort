//! Host management.
//!
//! Contains the methods that connect to, remove, and edit saved hosts.

use std::rc::Rc;

use gpui::*;
use crabport_core::t;

use crate::app_state::AppState;
use crate::components::host_selector::PanelSide;
use crate::components::notification::{Notification, NotificationLevel};
use crate::views::sessions::{AuthKind, ConnectionFormState, ConnectionHost, ConnectionKind};
use crabport_core::credential::{
    CredentialEntry, CredentialKind as CoreCredentialKind, HostEntry, PrivateKeyKind,
};

use super::CrabportApp;
use super::connection::upsert_proxy_for_host;

impl CrabportApp {
    /// Connect to a saved host by ID. Resolves the linked credential password
    /// and returns the newly opened terminal tab's id (or `None` if `host_id`
    /// was not found).
    pub fn connect_to_host(&mut self, host_id: i64, cx: &mut Context<Self>) -> Option<u64> {
        let host = match self.hosts.iter().find(|h| h.id == host_id) {
            Some(h) => h.clone(),
            None => {
                tracing::warn!("connect_to_host: host_id={host_id} not found in memory");
                return None;
            }
        };
        tracing::info!(
            "connect_to_host: id={} name={:?} kind={:?} {}:{}",
            host.id,
            host.name,
            host.kind,
            host.host,
            host.port
        );

        // Update last_login timestamp
        let _ = AppState::store(cx).lock().touch_host_login(host_id);
        if let Ok(all) = AppState::store(cx).lock().hosts() {
            self.hosts = all.into_iter().map(ConnectionHost::from).collect();
        }

        // Try to resolve password and private key from linked credential
        let cred = host.credential_id.and_then(|cid| {
            AppState::store(cx)
                .lock()
                .find_credential(cid)
                .ok()
                .flatten()
        });

        // Resolve password / passphrase based on credential kind
        let (password, private_key, passphrase) = match cred.as_ref() {
            Some(c) if c.kind == CoreCredentialKind::Certificate => (
                String::new(),
                if c.private_key.is_empty() {
                    None
                } else {
                    Some(c.private_key.as_str())
                },
                if c.secret.is_empty() {
                    None
                } else {
                    Some(c.secret.as_str())
                },
            ),
            Some(c) => (c.secret.clone(), None, None),
            None => (String::new(), None, None),
        };

        // Resolve the saved proxy (if any) into a ready-to-use config.
        let proxy_config = host.proxy_id.and_then(|pid| {
            AppState::store(cx)
                .lock()
                .find_proxy_config(pid)
                .ok()
                .flatten()
        });

        // Fetch the full stored host entry to get serial config fields
        // (baud rate, data bits, etc.) that aren't on the in-memory
        // ConnectionHost. Also used to resolve the startup command.
        let stored = AppState::store(cx).lock().find_host(host_id).ok().flatten();
        // Resolve the startup command (if any) from the stored host entry.
        let startup_command = stored
            .as_ref()
            .map(|h| h.startup_command.clone())
            .filter(|s| !s.is_empty());

        // Dispatch to the matching backend by connection kind. SSH keeps
        // its full auth (password / private key / passphrase); Telnet uses
        // password-only auth (credentials are sent via the terminal prompt
        // in v1). Serial opens a local serial port (no auth, no proxy).
        let tab_id = match host.kind {
            crate::views::sessions::ConnectionKind::Telnet => self.add_telnet_tab(
                &host.name,
                Some(host_id),
                &host.host,
                host.port,
                &host.username,
                &password,
                proxy_config,
                startup_command.as_deref(),
                cx,
            ),
            crate::views::sessions::ConnectionKind::Serial => {
                let s = stored.as_ref();
                // Device path is stored in the host field.
                let device = host.host.clone();
                let baud = s.and_then(|h| h.serial_baud_rate).unwrap_or(115200);
                let data_bits = s.and_then(|h| h.serial_data_bits).unwrap_or(8);
                let parity = s
                    .and_then(|h| h.serial_parity.as_deref())
                    .unwrap_or("none")
                    .to_string();
                let stop_bits = s.and_then(|h| h.serial_stop_bits).unwrap_or(1);
                let flow_control = s
                    .and_then(|h| h.serial_flow_control.as_deref())
                    .unwrap_or("none")
                    .to_string();
                self.add_serial_tab(
                    &host.name,
                    Some(host_id),
                    &device,
                    baud,
                    data_bits,
                    &parity,
                    stop_bits,
                    &flow_control,
                    startup_command.as_deref(),
                    cx,
                )
            }
            _ => {
                // Resolve the jump-host (bastion) chain, if configured.
                let jump_hosts = super::connection::resolve_jump_chain(
                    cx,
                    stored.as_ref().and_then(|h| h.jump_host_id),
                );
                self.add_ssh_tab(
                    &host.name,
                    Some(host_id),
                    &host.host,
                    host.port,
                    &host.username,
                    &password,
                    private_key,
                    passphrase,
                    proxy_config,
                    startup_command.as_deref(),
                    jump_hosts,
                    cx,
                )
            }
        };
        Some(tab_id)
    }

    /// Switch the SFTP tab's right panel to a different host (or Local).
    /// Activates the SFTP tab (id=1) first, then calls
    /// `switch_panel_host` on the shared `SftpTabView`. If the right panel
    /// is already connected to the same host, just jumps to the SFTP tab.
    pub fn switch_sftp_panel_host(
        &mut self,
        host_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.activate_tab(1);
        let sftp_view = self.sftp_view.clone();
        sftp_view.update(cx, |view, cx| {
            // If the right panel is already connected to this host, just
            // jump to the SFTP tab (already activated above). Otherwise,
            // connect.
            let already_connected = view.is_panel_connected_to(PanelSide::Right, host_id, cx);
            if !already_connected {
                view.switch_panel_host(PanelSide::Right, Some(host_id), window, cx);
            }
        });
    }

    // -----------------------------------------------------------------------
    // Host management
    // -----------------------------------------------------------------------

    pub fn remove_host(&mut self, host_id: i64, cx: &mut Context<Self>) {
        let host = self.hosts.iter().find(|h| h.id == host_id);
        if let Some(h) = host {
            if let Some(cred_id) = h.credential_id {
                let _ = AppState::store(cx).lock().remove_credential(cred_id);
            }
        }
        let _ = AppState::store(cx).lock().remove_host(host_id);
        self.hosts.retain(|h| h.id != host_id);
        cx.notify();
    }

    /// Open the connection form pre-filled from an existing host, but in
    /// *create* mode (no `editing_host_id`, a fresh row will be inserted on
    /// save). Wired to the row's right-click "Clone" action. The user can
    /// tweak any field (typically the name) and then either Save (persist
    /// without connecting) or Connect (persist + open a terminal tab).
    pub fn clone_host(&mut self, host_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_connection_form(cx);

        let host = self.hosts.iter().find(|h| h.id == host_id).cloned();
        if host.is_none() {
            return;
        }
        let h = host.unwrap();

        let cred = h.credential_id.and_then(|cid| {
            AppState::store(cx)
                .lock()
                .find_credential(cid)
                .ok()
                .flatten()
        });

        // Fetch the full stored host entry (includes startup_command, which
        // the in-memory ConnectionHost doesn't carry).
        let stored_host = AppState::store(cx).lock().find_host(host_id).ok().flatten();
        let startup_command = stored_host
            .as_ref()
            .map(|h| h.startup_command.clone())
            .unwrap_or_default();

        let mut form = ConnectionFormState::new(window, cx);

        // Restore the connection type so the form opens on the correct tab.
        form.kind = h.kind;

        form.name_input.update(cx, |state, cx| {
            // Pre-fill with a " (copy)" suffix so the user can tell at a
            // glance this is a clone, and the name doesn't collide.
            state.set_value(format!("{} (copy)", h.name), window, cx);
        });
        form.host_input.update(cx, |state, cx| {
            state.set_value(&h.host, window, cx);
        });
        form.port_input.update(cx, |state, cx| {
            state.set_value(&h.port.to_string(), window, cx);
        });
        form.user_input.update(cx, |state, cx| {
            state.set_value(&h.username, window, cx);
        });

        if let Some(c) = cred.as_ref() {
            match c.kind {
                CoreCredentialKind::Password => {
                    form.pass_input.update(cx, |state, cx| {
                        state.set_value(&c.secret, window, cx);
                    });
                }
                CoreCredentialKind::Certificate => {
                    form.auth_kind = AuthKind::Certificate;
                    form.passphrase_input.update(cx, |state, cx| {
                        state.set_value(&c.secret, window, cx);
                    });
                    match c.private_key_kind {
                        PrivateKeyKind::Path => {
                            form.private_key_path_input.update(cx, |state, cx| {
                                state.set_value(&c.private_key, window, cx);
                            });
                        }
                        PrivateKeyKind::Content => {
                            form.private_key_input.update(cx, |state, cx| {
                                state.set_value(&c.private_key, window, cx);
                            });
                        }
                    }
                }
            }
        }

        // Load the saved proxy (if any) so the user can edit / clear it.
        let saved_proxy = h.proxy_id.and_then(|pid| {
            AppState::store(cx)
                .lock()
                .find_proxy_config(pid)
                .ok()
                .flatten()
                .map(|cfg| (pid, cfg))
        });
        match saved_proxy {
            Some((pid, cfg)) => form.load_proxy(Some(pid), Some(&cfg), window, cx),
            None => form.load_proxy(None, None, window, cx),
        }

        // Restore the startup command (if any) so the user can edit it.
        if !startup_command.is_empty() {
            form.startup_command_input.update(cx, |state, cx| {
                state.set_value(&startup_command, window, cx);
            });
        }

        // Restore the jump-host selection (if any). Unlike Edit, there's no
        // `editing_host_id` to exclude — the clone is a brand-new host, so
        // the original host is a valid jump candidate.
        form.jump_host_id = stored_host
            .as_ref()
            .and_then(|h| h.jump_host_id)
            .filter(|&jid| jid != host_id);

        // Restore the serial config (if any) so the user can edit it.
        if let Some(ref h) = stored_host {
            if let Some(baud) = h.serial_baud_rate {
                form.serial_baud_rate_input.update(cx, |state, cx| {
                    state.set_value(&baud.to_string(), window, cx);
                });
            }
            form.serial_data_bits = h.serial_data_bits.unwrap_or(8);
            form.serial_parity = h
                .serial_parity
                .clone()
                .unwrap_or_else(|| "none".to_string());
            form.serial_stop_bits = h.serial_stop_bits.unwrap_or(1);
            form.serial_flow_control = h
                .serial_flow_control
                .clone()
                .unwrap_or_else(|| "none".to_string());
        }

        let app = cx.entity().clone();
        // Clone inherits the source host's group so it lands next to its
        // sibling in the sidebar.
        form.group_id = h.group_id;

        form.on_save = Some(Rc::new({
            let a = app.clone();
            move |kind: ConnectionKind, _w: &mut Window, cx: &mut App| {
                a.update(cx, |app, cx| {
                    app.save_new_host_from_form(kind, false, cx);
                });
            }
        }));
        form.on_connect = Some(Rc::new({
            let a = app.clone();
            move |kind: ConnectionKind, _w: &mut Window, cx: &mut App| {
                a.update(cx, |app, cx| {
                    app.save_new_host_from_form(kind, true, cx);
                });
            }
        }));
        form.on_close = Some(Rc::new({
            let a = app.clone();
            move |_w, cx| {
                a.update(cx, |app, cx| {
                    app.close_connection_form(cx);
                });
            }
        }));

        form.open(window, cx);
        self.connection_form = Some(form);
        cx.notify();
    }

    pub fn edit_host(&mut self, host_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_connection_form(cx);

        let host = self.hosts.iter().find(|h| h.id == host_id).cloned();
        if host.is_none() {
            return;
        }
        let h = host.unwrap();

        let cred = h.credential_id.and_then(|cid| {
            AppState::store(cx)
                .lock()
                .find_credential(cid)
                .ok()
                .flatten()
        });

        // Fetch the full stored host entry (includes startup_command, which
        // the in-memory ConnectionHost doesn't carry).
        let stored_host = AppState::store(cx).lock().find_host(host_id).ok().flatten();
        let startup_command = stored_host
            .as_ref()
            .map(|h| h.startup_command.clone())
            .unwrap_or_default();

        let mut form = ConnectionFormState::new(window, cx);

        // Restore the connection type so the form opens on the correct tab
        // (SSH / Telnet / Serial). Without this the form always defaults to
        // SSH and a saved Telnet host would appear as SSH when edited.
        form.kind = h.kind;

        form.name_input.update(cx, |state, cx| {
            state.set_value(&h.name, window, cx);
        });
        form.host_input.update(cx, |state, cx| {
            state.set_value(&h.host, window, cx);
        });
        form.port_input.update(cx, |state, cx| {
            state.set_value(&h.port.to_string(), window, cx);
        });
        form.user_input.update(cx, |state, cx| {
            state.set_value(&h.username, window, cx);
        });

        if let Some(c) = cred.as_ref() {
            match c.kind {
                CoreCredentialKind::Password => {
                    form.pass_input.update(cx, |state, cx| {
                        state.set_value(&c.secret, window, cx);
                    });
                }
                CoreCredentialKind::Certificate => {
                    form.auth_kind = AuthKind::Certificate;
                    form.passphrase_input.update(cx, |state, cx| {
                        state.set_value(&c.secret, window, cx);
                    });
                    // Restore the private key into the field it was originally
                    // entered in: PEM content → textarea, file path → read-only
                    // path input. `decode_private_key` resolves both at connect
                    // time, so keeping them in the right field is purely for
                    // the user's mental model when editing.
                    match c.private_key_kind {
                        PrivateKeyKind::Path => {
                            form.private_key_path_input.update(cx, |state, cx| {
                                state.set_value(&c.private_key, window, cx);
                            });
                        }
                        PrivateKeyKind::Content => {
                            form.private_key_input.update(cx, |state, cx| {
                                state.set_value(&c.private_key, window, cx);
                            });
                        }
                    }
                }
            }
        }

        // Load the saved proxy (if any) so the user can edit / clear it.
        // System proxies aren't persisted, so we only resolve a config for a
        // real `proxy_id`.
        let saved_proxy = h.proxy_id.and_then(|pid| {
            AppState::store(cx)
                .lock()
                .find_proxy_config(pid)
                .ok()
                .flatten()
                .map(|cfg| (pid, cfg))
        });
        tracing::info!(
            "edit_host: host_id={}, host.proxy_id={:?}, resolved_saved_proxy={}",
            h.id,
            h.proxy_id,
            saved_proxy.is_some()
        );
        match saved_proxy {
            Some((pid, cfg)) => form.load_proxy(Some(pid), Some(&cfg), window, cx),
            None => form.load_proxy(None, None, window, cx),
        }

        // Restore the startup command (if any) so the user can edit it.
        if !startup_command.is_empty() {
            form.startup_command_input.update(cx, |state, cx| {
                state.set_value(&startup_command, window, cx);
            });
        }

        // Restore the jump-host selection (if any) and record the host being
        // edited so the jump-host dropdown can exclude it (a host can't jump
        // through itself).
        form.editing_host_id = Some(host_id);
        form.jump_host_id = stored_host
            .as_ref()
            .and_then(|h| h.jump_host_id)
            .filter(|&jid| jid != host_id);

        // Restore the serial config (if any) so the user can edit it. Only
        // meaningful for `HostKind::Serial`, but harmless to copy regardless.
        if let Some(ref h) = stored_host {
            if let Some(baud) = h.serial_baud_rate {
                form.serial_baud_rate_input.update(cx, |state, cx| {
                    state.set_value(&baud.to_string(), window, cx);
                });
            }
            form.serial_data_bits = h.serial_data_bits.unwrap_or(8);
            form.serial_parity = h
                .serial_parity
                .clone()
                .unwrap_or_else(|| "none".to_string());
            form.serial_stop_bits = h.serial_stop_bits.unwrap_or(1);
            form.serial_flow_control = h
                .serial_flow_control
                .clone()
                .unwrap_or_else(|| "none".to_string());
        }

        let app = cx.entity().clone();
        let editing_host_id = h.id;
        let editing_cred_id = h.credential_id;
        let editing_proxy_id = h.proxy_id;
        // Preserve favorite + group across edits — the form doesn't expose
        // these, so without capturing them `update_host` would reset them.
        let editing_favorite = h.favorite;
        let editing_group_id = h.group_id;

        form.editing = true;
        form.group_id = editing_group_id;

        form.on_connect = Some(Rc::new({
            let app = app.clone();
            move |kind: ConnectionKind, _w: &mut Window, cx: &mut App| {
                tracing::info!(
                    "edit_host: on_connect fired — editing_proxy_id={:?}",
                    editing_proxy_id
                );
                app.update(cx, |app, cx| {
                    // Validate required fields before doing anything. If the
                    // form is invalid, per-field errors are shown and a toast
                    // is surfaced; the save flow is aborted.
                    if !app.validate_connection_form(cx) {
                        return;
                    }
                    let (name, host, port_num, username, password, passphrase, auth_kind, private_key, private_key_kind, proxy_config, startup_command, serial_baud_rate, serial_data_bits, serial_parity, serial_stop_bits, serial_flow_control) = {
                        let f = app.connection_form.as_ref().unwrap();
                        tracing::info!(
                            "edit_host: reading form — proxy_kind={:?}, form.proxy_id={:?}, proxy_url={:?}",
                            f.proxy_kind,
                            f.proxy_id,
                            f.proxy_url_text(cx)
                        );
                        let n = f.name_text(cx);
                        let h = f.host_text(cx);
                        let p: u16 = f.port_text(cx).parse().unwrap_or(22);
                        let u = f.user_text(cx);
                        let pw = f.pass_text(cx);
                        let pp = f.passphrase_text(cx);
                        let ak = f.auth_kind;
                        let (pk, pk_kind) = f.private_key_value(cx);
                        let pc = f.proxy_config(cx);
                        let sc = f.startup_command_text(cx);
                        // Read serial config from the form so the user's edits
                        // are persisted (same as every other field). For
                        // non-serial hosts these are all `None` — the form
                        // fields stay at their defaults but we only look at
                        // them when kind == Serial.
                        let sb = f.serial_baud_rate(cx);
                        let sd = f.serial_data_bits(cx);
                        let sp = f.serial_parity(cx);
                        let ss = f.serial_stop_bits(cx);
                        let sf = f.serial_flow_control(cx);
                        (n, h, p, u, pw, pp, ak, pk, pk_kind, pc, sc, sb, sd, sp, ss, sf)
                    };
                    app.close_connection_form(cx);

                    let (cred_kind, secret, pk, pk_kind) = match auth_kind {
                        AuthKind::Password => (
                            CoreCredentialKind::Password,
                            password.clone(),
                            String::new(),
                            PrivateKeyKind::Content,
                        ),
                        AuthKind::Certificate => (
                            CoreCredentialKind::Certificate,
                            passphrase.clone(),
                            private_key.clone(),
                            private_key_kind,
                        ),
                    };

                    if let Some(old_cred_id) = editing_cred_id {
                        let _ = AppState::store(cx).lock().remove_credential(old_cred_id);
                    }

                    let cred = CredentialEntry {
                        id: 0,
                        name: name.clone(),
                        kind: cred_kind,
                        anonymous: true,
                        secret,
                        private_key: pk,
                        private_key_kind: pk_kind,
                        public_key: String::new(),
                        certificate: String::new(),
                    };
                    let new_cred_id = AppState::store(cx)
                        .lock()
                        .add_credential(&cred)
                        .unwrap_or(0);

                    let entry = HostEntry {
                        id: editing_host_id,
                        name: name.clone(),
                        host: host.clone(),
                        port: port_num,
                        username: username.clone(),
                        credential_id: Some(new_cred_id),
                        kind: kind.into(),
                        last_login: None,
                        favorite: editing_favorite,
                        proxy_id: upsert_proxy_for_host(&proxy_config, editing_proxy_id, cx),
                        group_id: app
                            .connection_form
                            .as_ref()
                            .and_then(|f| f.group_id),
                        startup_command: startup_command.clone(),
                        serial_baud_rate,
                        serial_data_bits,
                        serial_parity,
                        serial_stop_bits,
                        serial_flow_control,
                        // Jump hosts only apply to SSH; drop selections that
                        // would create a cycle (self-reference, or a chain
                        // that already passes through this host) — the
                        // dropdown filters these, this is the save-time
                        // backstop for stale form state.
                        jump_host_id: if kind == ConnectionKind::SSH {
                            app.connection_form
                                .as_ref()
                                .and_then(|f| f.jump_host_id)
                                .filter(|&jid| {
                                    !super::connection::jump_would_cycle(
                                        cx,
                                        editing_host_id,
                                        jid,
                                    )
                                })
                        } else {
                            None
                        },
                        os_id: None,
                    };
                    tracing::info!(
                        "edit_host: on_connect — editing_proxy_id={:?}, resolved_entry.proxy_id={:?}",
                        editing_proxy_id,
                        entry.proxy_id
                    );
                    let save_result = AppState::store(cx).lock().update_host(&entry);
                    let host_name = name.clone();
                    app.app_ctx.notifications.update(cx, |c, cx| {
                        let (title, msg, level) = match &save_result {
                            Ok(()) => (
                                t!("hosts.notif_saved_title").to_string(),
                                t!("hosts.notif_saved_msg", name = host_name.as_str()).to_string(),
                                NotificationLevel::Success,
                            ),
                            Err(e) => {
                                tracing::error!("update_host failed: {e}");
                                (
                                    t!("hosts.notif_save_failed_title").to_string(),
                                    t!("hosts.notif_save_failed_msg", name = host_name.as_str())
                                        .to_string(),
                                    NotificationLevel::Danger,
                                )
                            }
                        };
                        c.show(
                            Notification::new(title)
                                .level(level)
                                .message(msg)
                                .duration(std::time::Duration::from_secs(
                                    if save_result.is_ok() { 3 } else { 5 },
                                )),
                            cx,
                        );
                    });
                    if save_result.is_err() {
                        return;
                    }

                    if let Some(h) = app.hosts.iter_mut().find(|h| h.id == editing_host_id) {
                        h.name = name.clone();
                        h.host = host.clone();
                        h.port = port_num;
                        h.username = username.clone();
                        h.credential_id = Some(new_cred_id);
                        h.proxy_id = entry.proxy_id;
                        h.favorite = editing_favorite;
                        h.group_id = entry.group_id;
                    }

                    cx.notify();
                });
            }
        }));

        form.on_close = Some(Rc::new({
            let app = app.clone();
            move |_w, cx| {
                app.update(cx, |app, cx| {
                    app.close_connection_form(cx);
                });
            }
        }));

        form.open(window, cx);
        self.connection_form = Some(form);
        cx.notify();
    }
}
