use std::io::Cursor;
use std::sync::Arc;

use async_broadcast::{InactiveReceiver, Sender as BroadcastSender, broadcast};
use async_channel::{Sender as MpscSender, unbounded};
use parking_lot::{Mutex as PlMutex, RwLock};
use russh::{
    Channel, ChannelMsg,
    client::{self, Msg},
};
use tokio::task::AbortHandle;
use tokio::time::interval;
use tokio::{select, sync::Mutex as TokioMutex};

use crabport_core::credential::{ProxyConfig, build_startup_command_bytes};
use crabport_sftp::CrabPortSftp;
use crabport_terminal::runtime::TOKIO;
use crabport_terminal::terminal::{BackendEvent, RemoteMetrics, RemoteStatus};

use crate::crabport_tunnel::CrabPortTunnel;
use crate::handler::SshHandler;
use crate::jump::{JumpChainGuard, connect_through_jumps};
use crate::keys::{decode_private_key, private_key_for_auth};
use crate::known_hosts::KnownHosts;
use crate::monitor::monitor_loop;
use crate::session::SshConnectionInfo;
use crate::transfer::SftpTransferHandle;
use ::crabport_tunnel::ReverseForwardRegistry;
use secrecy::ExposeSecret;

/// Connect a russh session over a (possibly proxied) stream.
///
/// Thin bridge: builds the stream via `crabport_proxy::connect` (direct,
/// SOCKS5, or HTTP/HTTPS CONNECT), then hands it to
/// `russh::client::connect_stream`.
pub(crate) async fn connect_russh<H>(
    config: Arc<client::Config>,
    proxy: &Option<ProxyConfig>,
    target_host: &str,
    target_port: u16,
    handler: H,
) -> Result<client::Handle<H>, H::Error>
where
    H: russh::client::Handler + Send + 'static,
{
    let stream = crabport_proxy::connect(proxy, target_host, target_port)
        .await
        .map_err(|e| <H::Error as From<russh::Error>>::from(russh::Error::from(e)))?;
    client::connect_stream(config, stream, handler).await
}

// Re-export the public handler-API types so existing callers using
// `crabport_ssh::backend::HostKeyInfo` / `HostKeyVerifier` keep working after
// the split.
#[allow(unused_imports)]
pub use crate::handler::{HostKeyInfo, HostKeyVerifier, HostKeyVerifyFuture};

// ---------------------------------------------------------------------------
// Internal command queue
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) enum Command {
    Write(Vec<u8>),
    Resize(u16, u16),
    Close,
}

// ---------------------------------------------------------------------------
// Shared monitor state
// ---------------------------------------------------------------------------

/// State shared between the SSH event loop and the monitor task.
pub(crate) struct MonitorState {
    pub(crate) status: RemoteStatus,
    pub(crate) metrics: RemoteMetrics,
}

// ---------------------------------------------------------------------------
// SshBackend
// ---------------------------------------------------------------------------

/// SSH terminal backend.
///
/// Connects via TCP, authenticates, opens a PTY session, then enters a
/// single `tokio::select!` event loop that handles reads, writes, and
/// resizes — no mutex needed because only one task touches the channel.
pub struct SshBackend {
    pub(crate) command_tx: MpscSender<Command>,
    pub(crate) event_tx: BroadcastSender<BackendEvent>,
    pub(crate) _event_rx: InactiveReceiver<BackendEvent>,
    pub(crate) monitor: Arc<RwLock<MonitorState>>,
    pub(crate) _on_status: Arc<dyn Fn(String) + Send + Sync>,
    pub(crate) handle: Arc<TokioMutex<Option<Arc<TokioMutex<client::Handle<SshHandler>>>>>>,
    pub(crate) sftp_entries: Arc<RwLock<Option<Arc<Vec<crabport_sftp::FileEntry>>>>>,
    pub(crate) sftp_cwd: Arc<RwLock<Option<Arc<String>>>>,
    /// Cached SFTP subsystem session. Reused across navigations so we don't
    /// pay the cost of opening a fresh SFTP channel (and leaking the old
    /// one) on every `sftp_navigate` call. Lazily (re)connected if `None`,
    /// e.g. after the server closes the channel or on first use.
    pub(crate) sftp_session: Arc<TokioMutex<Option<crabport_sftp::SftpBackend>>>,
    /// Abort handles for in-flight SFTP transfer tasks (download / upload /
    /// delete) spawned via `TOKIO.spawn` in the `CrabPortTerminal` impl.
    /// Tracked so that `Command::Close` can cancel them instead of letting
    /// them outlive the terminal: a transfer task holds its own
    /// `SftpTransferHandle` (with `Arc` clones of the SSH handle + SFTP
    /// session cache + event sink), so without explicit cancellation the
    /// underlying SSH connection would stay alive — and keep streaming
    /// bytes / opening new SFTP channels — until the transfer finished on
    /// its own, even after the user closed the terminal tab.
    pub(crate) transfer_tasks: Arc<PlMutex<Vec<AbortHandle>>>,
    /// Registry of active Remote (`-R`) forwards. Shared (via `Clone`)
    /// between this backend and its `SshHandler` so the
    /// `server_channel_open_forwarded_tcpip` callback can dispatch inbound
    /// remote-forward connections to the local target registered by a
    /// `TunnelManager` started from this tab's panel.
    pub(crate) reverse_registry: ReverseForwardRegistry,
    /// Keeps the intermediate jump-host sessions alive when this connection
    /// goes through a bastion chain — the target session's transport rides
    /// a `direct-tcpip` channel of the last hop, so dropping a hop handle
    /// would kill the whole connection. Shared with every pane backend
    /// spawned via [`Self::new_channel_backend`] (they reuse the same
    /// connection), so the chain is only torn down once ALL backends of
    /// this connection have dropped. `None` for direct connections and
    /// until the connect task finishes.
    pub(crate) jump_guard: Arc<PlMutex<Option<JumpChainGuard>>>,
}

impl SshBackend {
    pub fn new(
        info: SshConnectionInfo,
        cols: u16,
        rows: u16,
        on_status: Arc<dyn Fn(String) + Send + Sync>,
        verifier: Option<HostKeyVerifier>,
    ) -> Self {
        let (event_tx, event_rx) = broadcast(1024);
        let _event_rx = event_rx.deactivate();
        let (command_tx, command_rx) = unbounded::<Command>();

        let monitor = Arc::new(RwLock::new(MonitorState {
            status: RemoteStatus::Connecting,
            metrics: RemoteMetrics::default(),
        }));
        let handle: Arc<TokioMutex<Option<Arc<TokioMutex<client::Handle<SshHandler>>>>>> =
            Arc::new(TokioMutex::new(None));

        let sftp_entries: Arc<RwLock<Option<Arc<Vec<crabport_sftp::FileEntry>>>>> =
            Arc::new(RwLock::new(None));
        let sftp_entries2 = sftp_entries.clone();
        let sftp_cwd: Arc<RwLock<Option<Arc<String>>>> = Arc::new(RwLock::new(None));
        let sftp_cwd2 = sftp_cwd.clone();
        let sftp_session: Arc<TokioMutex<Option<crabport_sftp::SftpBackend>>> =
            Arc::new(TokioMutex::new(None));
        let sftp_session2 = sftp_session.clone();
        let transfer_tasks: Arc<PlMutex<Vec<AbortHandle>>> = Arc::new(PlMutex::new(Vec::new()));
        let transfer_tasks_close = transfer_tasks.clone();

        // Reverse-forward registry shared between this backend and its
        // `SshHandler`: the handler consults it to dispatch inbound
        // Remote-tunnel connections, the `TunnelManager` (started from this
        // tab's panel) registers/stops forwards on it.
        let reverse_registry = ReverseForwardRegistry::new();
        let reverse_registry_for_handler = reverse_registry.clone();

        let jump_guard: Arc<PlMutex<Option<JumpChainGuard>>> = Arc::new(PlMutex::new(None));
        let jump_guard_for_task = jump_guard.clone();

        let event_tx2 = event_tx.clone();
        let monitor2 = monitor.clone();
        let on_status2 = on_status.clone();
        let handle_for_spawn = handle.clone();
        let host_for_handler = info.host.clone();
        let port_for_handler = info.port;
        let verifier_for_handler = verifier.clone();

        TOKIO.spawn(async move {
            // ---- Connect ----
            let addr = format!("{}:{}", info.host, info.port);
            tracing::info!("SSH: connecting to {}", addr);
            on_status2(format!("Connecting to {}", addr));

            // Open the known_hosts store. Failure here is non-fatal — we
            // just fall back to prompting on every connect.
            let known_hosts = match KnownHosts::open() {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!("SSH: could not open known_hosts store ({e})");
                    None
                }
            };

            let handler = SshHandler {
                host: host_for_handler,
                port: port_for_handler,
                known_hosts,
                verifier: verifier_for_handler.clone(),
                reverse_registry: reverse_registry_for_handler,
            };

            let mut config = client::Config::default();
            // Enable russh's protocol-level keepalive
            // (`keepalive@openssh.com` GLOBAL_REQUEST). It exercises the
            // transport without touching the remote PTY window size —
            // unlike a `window_change(0,0,0,0)` probe, which sets the
            // remote winsize to 0x0 and makes TUI apps (opencode/tmux)
            // redraw to a degenerate size ("auto-zoom" symptom). `None`
            // keeps the existing "keepalive disabled" semantics.
            config.keepalive_interval = crabport_core::config::snapshot()
                .appearance
                .terminal
                .effective_keepalive();
            let config = Arc::new(config);
            // Direct: plain (possibly proxied) TCP + handshake. With jump
            // hosts: connect + authenticate each hop, then run the target
            // handshake over a `direct-tcpip` channel of the last hop. The
            // guard keeping the hop sessions alive is parked in the shared
            // `jump_guard` slot so pane backends (which reuse this
            // connection) keep it alive too.
            let connect_result = if info.jump_hosts.is_empty() {
                connect_russh(config, &info.proxy, &info.host, info.port, handler)
                    .await
                    .map(|sh| (sh, JumpChainGuard::empty()))
                    .map_err(|e| e.to_string())
            } else {
                connect_through_jumps(
                    config,
                    &info.jump_hosts,
                    &info.host,
                    info.port,
                    handler,
                    verifier_for_handler,
                    &*on_status2,
                )
                .await
            };
            let mut sh = match connect_result {
                Ok((sh, guard)) => {
                    *jump_guard_for_task.lock() = Some(guard);
                    on_status2("TCP connection established".into());
                    sh
                }
                Err(e) => {
                    tracing::error!("SSH: connect failed: {e}");
                    {
                        let mut m = monitor2.write();
                        m.status = RemoteStatus::Disconnected;
                    }
                    let _ = event_tx2.broadcast(BackendEvent::Error(e)).await;
                    return;
                }
            };

            tracing::info!(
                "SSH: auth decision — uses_key_auth={}, private_key={}, has_passphrase={}, username={}",
                info.uses_key_auth(),
                info.private_key.is_some(),
                info.passphrase.is_some(),
                info.username,
            );
            if info.uses_key_auth() {
                on_status2("Authenticating with public key...".into());

                let key_str = info
                    .private_key
                    .as_ref()
                    .map(|s| s.expose_secret())
                    .unwrap_or("");
                tracing::info!("SSH: private key length={}, starts_with_BEGIN={}", key_str.len(), key_str.contains("BEGIN"));
                let key_pair = match decode_private_key(
                    key_str,
                    info.passphrase.as_ref().map(|s| s.expose_secret()),
                ) {
                    Ok(kp) => kp,
                    Err(e) => {
                        tracing::error!("SSH: failed to decode private key: {e}");
                        {
                            let mut m = monitor2.write();
                            m.status = RemoteStatus::Disconnected;
                        }
                        let _ = event_tx2
                            .broadcast(BackendEvent::Error(format!(
                                "Public key decode failed: {e}"
                            )))
                            .await;
                        return;
                    }
                };

                let key_with_hash = private_key_for_auth(&sh, key_pair).await;
                let auth_result = sh
                    .authenticate_publickey(&info.username, key_with_hash)
                    .await;

                tracing::info!("SSH: publickey auth result = {:?}", auth_result);
                match auth_result {
                    Ok(client::AuthResult::Success) => {
                        on_status2("Public key authentication succeeded".into());
                    }
                    Ok(client::AuthResult::Failure { .. }) => {
                        tracing::error!("SSH: key auth rejected");
                        {
                            let mut m = monitor2.write();
                            m.status = RemoteStatus::Disconnected;
                        }
                        let _ = event_tx2
                            .broadcast(BackendEvent::Error(
                                "Public key authentication failed".into(),
                            ))
                            .await;
                        return;
                    }
                    Err(e) => {
                        tracing::error!("SSH: key auth failed: {e}");
                        {
                            let mut m = monitor2.write();
                            m.status = RemoteStatus::Disconnected;
                        }
                        let _ = event_tx2
                            .broadcast(BackendEvent::Error(format!(
                                "Public key authentication failed: {e}"
                            )))
                            .await;
                        return;
                    }
                }
            } else {
                tracing::info!("SSH: using password auth (private_key is None)");
                on_status2("Authenticating with password...".into());
                match sh
                    .authenticate_password(&info.username, info.password.expose_secret())
                    .await
                {
                    Ok(client::AuthResult::Success) => {
                        tracing::info!("SSH: password auth succeeded");
                        on_status2("Password authentication succeeded".into());
                    }
                    Ok(client::AuthResult::Failure { .. }) => {
                        tracing::error!("SSH: password auth rejected");
                        {
                            let mut m = monitor2.write();
                            m.status = RemoteStatus::Disconnected;
                        }
                        let _ = event_tx2
                            .broadcast(BackendEvent::Error("Password authentication failed".into()))
                            .await;
                        return;
                    }
                    Err(e) => {
                        tracing::error!("SSH: auth failed: {e}");
                        {
                            let mut m = monitor2.write();
                            m.status = RemoteStatus::Disconnected;
                        }
                        let _ = event_tx2
                            .broadcast(BackendEvent::Error(format!(
                                "Password authentication failed: {e}"
                            )))
                            .await;
                        return;
                    }
                }
            }

            // ---- Open session channel ----
            on_status2("Opening session channel...".into());
            let mut channel: Channel<Msg> = match sh.channel_open_session().await {
                Ok(ch) => {
                    on_status2("Session channel opened".into());
                    ch
                }
                Err(e) => {
                    tracing::error!("SSH: open session failed: {e}");
                    {
                        let mut m = monitor2.write();
                        m.status = RemoteStatus::Disconnected;
                    }
                    let _ = event_tx2
                        .broadcast(BackendEvent::Error(format!(
                            "Session channel open failed: {e}"
                        )))
                        .await;
                    return;
                }
            };

            // ---- Request PTY ----
            on_status2(format!("Requesting PTY ({}x{})...", cols, rows));
            // Use the broadly compatible `xterm-256color` terminal type. We do
            // NOT declare `xterm-kitty`: many remote tools (older tmux/screen,
            // ncurses apps without the kitty terminfo) reject an unknown TERM
            // and fail outright (e.g. `tmux attach` → "missing or unsuitable
            // terminal"). The kitty keyboard protocol and SGR mouse reporting
            // are negotiated independently via escape sequences, so they keep
            // working without changing TERM.
            let term = "xterm-256color".to_string();
            if let Err(e) = channel
                .request_pty(false, &term, cols as u32, rows as u32, 0, 0, &[])
                .await
            {
                tracing::error!("SSH: PTY request failed: {e}");
                {
                    let mut m = monitor2.write();
                    m.status = RemoteStatus::Disconnected;
                }
                let _ = event_tx2
                    .broadcast(BackendEvent::Error(format!("PTY request failed: {e}")))
                    .await;
                return;
            }
            on_status2("PTY allocated".into());

            // ---- Start shell ----
            on_status2("Starting shell...".into());
            if let Err(e) = channel.request_shell(true).await {
                tracing::error!("SSH: shell request failed: {e}");
                {
                    let mut m = monitor2.write();
                    m.status = RemoteStatus::Disconnected;
                }
                let _ = event_tx2
                    .broadcast(BackendEvent::Error(format!("Shell request failed: {e}")))
                    .await;
                return;
            }
            on_status2("Shell started".into());

            // NOTE: We deliberately do NOT proactively send a kitty-keyboard
            // enable sequence here.  The protocol should be negotiated by the
            // application running inside the terminal (e.g. opencode) via the
            // standard query/enable sequences.  Pre-emptively injecting CSI u
            // garbage on connection causes literal `5u` characters to appear in
            // plain shell prompts.

            // ---- Send startup command (if any) ----
            // Each line is sent followed by `\r` so the remote shell executes
            // it. We do this before the event loop starts so the command is
            // the first thing the shell receives.
            if !info.startup_command.is_empty() {
                let payload = build_startup_command_bytes(&info.startup_command);
                tracing::info!(
                    "SSH: sending startup command ({} bytes)",
                    payload.len()
                );
                if let Err(e) = channel.data(Cursor::new(payload)).await {
                    tracing::warn!("SSH: startup command write error: {e}");
                }
            }

            // Mark as connected
            {
                let mut m = monitor2.write();
                m.status = RemoteStatus::Connected;
            }

            // ---- Try SFTP ----
            // Open the SFTP subsystem once and cache it for the lifetime of
            // the connection. Subsequent `sftp_navigate` calls reuse this
            // session instead of opening (and leaking) a new channel each
            // time.
            match crabport_sftp::SftpBackend::connect(&sh).await {
                Ok(sftp) => {
                    tracing::info!("SSH: SFTP subsystem available");
                    // Resolve cwd
                    match sftp.canonicalize(".").await {
                        Ok(cwd) => {
                            *sftp_cwd2.write() = Some(Arc::new(cwd));
                        }
                        Err(e) => tracing::warn!("SSH: SFTP canonicalize failed ({e})"),
                    }
                    match sftp.read_dir(".").await {
                        Ok(entries) => {
                            *sftp_entries2.write() = Some(Arc::new(entries));
                        }
                        Err(e) => tracing::warn!("SSH: SFTP read_dir failed ({e})"),
                    }
                    *sftp_session2.lock().await = Some(sftp);
                }
                Err(e) => tracing::warn!("SSH: SFTP subsystem not available ({e})"),
            }

            // ---- Spawn monitor task ----
            // Wrap the Handle in Arc<TokioMutex> so the monitor task can use it.
            // Handle is not Clone, so we share it via Arc.
            let handle_for_monitor = Arc::new(TokioMutex::new(sh));

            // Share the same Arc with SshBackend for SFTP access.
            *handle_for_spawn.lock().await = Some(handle_for_monitor.clone());

            let monitor_for_task = monitor2.clone();
            TOKIO.spawn(async move {
                monitor_loop(handle_for_monitor, info, monitor_for_task).await;
            });

            // ---- Keepalive (heartbeat) ----
            // Read the interval once per connection: changing the setting
            // applies to the NEXT connection, not this one. `None` disables
            // probing entirely (the select! arm stays pending forever).
            //
            // Two complementary keepalive layers are deliberately active:
            //   1. `config.keepalive_interval` (set in the Config above)
            //      makes russh emit `keepalive@openssh.com` GLOBAL_REQUESTs —
            //      transport-level liveness that never touches the PTY. Not
            //      every server implements that extension, though.
            //   2. The ticker below re-sends the last known window size over
            //      the channel. Sending identical dimensions is a genuine
            //      no-op for the remote PTY (Linux only raises SIGWINCH when
            //      TIOCSWINSZ actually changes) while still exercising the
            //      channel's send path, which fails locally if the transport
            //      is dead. This covers servers without keepalive support and
            //      sessions without a PTY (tunnels).
            let keepalive = crabport_core::config::snapshot()
                .appearance
                .terminal
                .effective_keepalive();
            let mut ticker = keepalive.map(|d| interval(d));

            // Track the last window size we told the remote PTY about. The
            // keepalive probe re-sends this exact size so it stays a true
            // no-op — Linux only raises SIGWINCH when TIOCSWINSZ actually
            // changes the size — while still exercising the channel's send
            // path to detect a dead transport.
            let mut last_window: Option<(u32, u32)> = Some((cols as u32, rows as u32));

            // ---- Event loop (read + cmd via tokio::select!) ----
            loop {
                select! {
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                // russh hands out its own `CryptoVec`, which
                                // cannot be adopted by `Bytes`; copy it into
                                // one shared buffer here (the broadcast clones
                                // per subscriber are then refcount bumps).
                                let _ = event_tx2
                                    .broadcast(BackendEvent::Data(
                                        bytes::Bytes::copy_from_slice(&data),
                                    ))
                                    .await;
                            }
                            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                                tracing::info!("SSH: channel closed by remote");
                                {
                                    let mut m = monitor2.write();
                                    m.status = RemoteStatus::Disconnected;
                                }
                                let _ = event_tx2.broadcast(BackendEvent::Closed).await;
                                return;
                            }
                            _ => {}
                        }
                    }
                    cmd = command_rx.recv() => {
                        match cmd {
                            Ok(Command::Write(data)) => {
                                if let Err(_e) = channel.data(Cursor::new(data)).await {
                                    tracing::warn!("SSH: write error: {_e}");
                                }
                            }
                            Ok(Command::Resize(cols, rows)) => {
                                last_window = Some((cols as u32, rows as u32));
                                if let Err(_e) = channel
                                    .window_change(cols as u32, rows as u32, 0, 0)
                                    .await
                                {
                                    tracing::warn!("SSH: window change error: {_e}");
                                }
                            }
                            Ok(Command::Close) | Err(_) => {
                                // Abort any in-flight SFTP transfer tasks before
                                // tearing down the channel. Each transfer task
                                // holds its own `SftpTransferHandle` (with `Arc`
                                // clones of the SSH handle + SFTP session cache),
                                // so without aborting them the SSH connection
                                // would stay alive — and the transfers would
                                // keep streaming / opening new SFTP channels —
                                // until they finished on their own, even though
                                // the user closed the terminal. Aborting drops
                                // those `Arc` clones at the next `.await` point,
                                // letting the SSH handle actually be released.
                                let aborted = {
                                    let mut tasks = transfer_tasks_close.lock();
                                    let v = tasks.drain(..).collect::<Vec<_>>();
                                    v
                                };
                                tracing::info!(
                                    "SSH: close — aborting {} in-flight transfer task(s)",
                                    aborted.len()
                                );
                                for handle in aborted {
                                    handle.abort();
                                }
                                let _ = channel.eof().await;
                                // Close the cached SFTP session (if any) so the
                                // server-side channel is torn down cleanly
                                // rather than lingering until the SSH
                                // connection itself drops. Note: a transfer
                                // task that already `take`-or-opened the cached
                                // session may still hold a live session; that's
                                // fine — it'll be dropped (and its channel
                                // closed) when the aborted task's future is
                                // dropped along with its `SftpTransferHandle`.
                                if let Some(sftp) = sftp_session2.lock().await.take() {
                                    let _ = sftp.close().await;
                                }
                                {
                                    let mut m = monitor2.write();
                                    m.status = RemoteStatus::Disconnected;
                                }
                                let _ = event_tx2.broadcast(BackendEvent::Closed).await;
                                return;
                            }
                        }
                    }
                    // Keepalive probe — fires on the configured interval.
                    // When keepalive is disabled (`ticker == None`) the arm
                    // awaits `pending()` forever, so it adds no overhead.
                    _ = async {
                        match &mut ticker {
                            Some(t) => {
                                t.tick().await;
                            }
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // No-op window-change probe: re-send the CURRENT
                        // window size. Sending identical dimensions
                        // exercises the channel's send path (detecting a
                        // dead transport locally via `send_msg`) but leaves
                        // the remote PTY untouched — Linux only raises
                        // SIGWINCH when the size actually changes. This is
                        // critical for TUI apps like opencode or tmux: a
                        // `window_change(0,0,0,0)` probe would set the
                        // remote winsize to 0x0 and make them redraw to a
                        // degenerate viewport ("auto-zoom"). If we never
                        // resized, skip the probe entirely.
                        if let Some((cw, ch)) = last_window {
                            if let Err(_e) = channel.window_change(cw, ch, 0, 0).await {
                                tracing::warn!(
                                    "SSH: keepalive probe failed: {_e} — treating as disconnected"
                                );
                                {
                                    let mut m = monitor2.write();
                                    m.status = RemoteStatus::Disconnected;
                                }
                                let _ = event_tx2.broadcast(BackendEvent::Closed).await;
                                return;
                            }
                        }
                    }
                }
            }
        });

        Self {
            command_tx,
            event_tx,
            _event_rx,
            monitor,
            _on_status: on_status,
            handle,
            sftp_entries,
            sftp_cwd,
            sftp_session,
            transfer_tasks,
            reverse_registry,
            jump_guard,
        }
    }

    /// Open a **new PTY channel** on the existing authenticated SSH
    /// connection and return a fresh `SshBackend` that drives only that
    /// channel's event loop. The returned backend shares the same SSH
    /// `handle`, monitor state, SFTP session, and reverse-forward registry
    /// — so SFTP / tunnels / monitor work across all panes — but has its
    /// own independent command queue + event broadcast so each pane's
    /// input/output is isolated.
    ///
    /// Returns `Err` if the connection isn't established yet, or if
    /// channel/PTY/shell allocation fails.
    pub async fn new_channel_backend(&self, cols: u16, rows: u16) -> anyhow::Result<Self> {
        // Acquire the shared handle.
        let handle_guard = self.handle.lock().await;
        let sh = handle_guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("SSH connection not yet established"))?;
        let sh = sh.lock().await;

        // Open a new session channel on the existing connection.
        let mut channel: Channel<Msg> = sh
            .channel_open_session()
            .await
            .map_err(|e| anyhow::anyhow!("channel_open_session failed: {e}"))?;

        // Request PTY. Use the broadly compatible `xterm-256color` terminal
        // type (see the comment at the other `request_pty` call for why we
        // avoid `xterm-kitty`). Kitty keyboard + SGR mouse are negotiated via
        // escape sequences, independent of TERM.
        let term = "xterm-256color".to_string();
        channel
            .request_pty(false, &term, cols as u32, rows as u32, 0, 0, &[])
            .await
            .map_err(|e| anyhow::anyhow!("request_pty failed: {e}"))?;

        // Start shell.
        channel
            .request_shell(true)
            .await
            .map_err(|e| anyhow::anyhow!("request_shell failed: {e}"))?;

        // NOTE: we deliberately do NOT inject a kitty-keyboard enable
        // sequence (`\e[>Nu`) here, matching the main connection path in
        // `SshBackend::new`. Pre-emptively sending it makes plain shells
        // echo literal garbage (e.g. `5u`) in their prompts. The protocol is
        // negotiated on demand by the program inside the terminal via
        // `TerminalSession::scan_kitty_negotiation`.

        drop(sh);
        drop(handle_guard);

        // Build a new backend struct that shares the connection-level state
        // but has its own command queue + event broadcast + event loop.
        let (event_tx, event_rx) = broadcast(1024);
        let _event_rx = event_rx.deactivate();
        let (command_tx, command_rx) = unbounded::<Command>();

        let event_tx2 = event_tx.clone();
        let monitor2 = self.monitor.clone();
        let sftp_session2 = self.sftp_session.clone();
        let sftp_entries2 = self.sftp_entries.clone();
        let sftp_cwd2 = self.sftp_cwd.clone();
        let transfer_tasks: Arc<PlMutex<Vec<AbortHandle>>> = Arc::new(PlMutex::new(Vec::new()));
        let transfer_tasks_close = transfer_tasks.clone();

        TOKIO.spawn(async move {
            loop {
                select! {
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                // russh hands out its own `CryptoVec`, which
                                // cannot be adopted by `Bytes`; copy it into
                                // one shared buffer here (the broadcast clones
                                // per subscriber are then refcount bumps).
                                let _ = event_tx2
                                    .broadcast(BackendEvent::Data(
                                        bytes::Bytes::copy_from_slice(&data),
                                    ))
                                    .await;
                            }
                            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                                let _ = event_tx2.broadcast(BackendEvent::Closed).await;
                                return;
                            }
                            _ => {}
                        }
                    }
                    cmd = command_rx.recv() => {
                        match cmd {
                            Ok(Command::Write(data)) => {
                                let _ = channel.data(Cursor::new(data)).await;
                            }
                            Ok(Command::Resize(cols, rows)) => {
                                let _ = channel
                                    .window_change(cols as u32, rows as u32, 0, 0)
                                    .await;
                            }
                            Ok(Command::Close) | Err(_) => {
                                let aborted = {
                                    let mut tasks = transfer_tasks_close.lock();
                                    tasks.drain(..).collect::<Vec<_>>()
                                };
                                for handle in aborted {
                                    handle.abort();
                                }
                                let _ = channel.eof().await;
                                let _ = event_tx2.broadcast(BackendEvent::Closed).await;
                                return;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            command_tx,
            event_tx,
            _event_rx,
            monitor: monitor2,
            _on_status: self._on_status.clone(),
            handle: self.handle.clone(),
            sftp_entries: sftp_entries2,
            sftp_cwd: sftp_cwd2,
            sftp_session: sftp_session2,
            transfer_tasks,
            reverse_registry: self.reverse_registry.clone(),
            jump_guard: self.jump_guard.clone(),
        })
    }

    // -----------------------------------------------------------------------
    // File transfer (implicit gzip + remote tmp staging)
    // -----------------------------------------------------------------------
    //
    // Both directions follow the same pattern to keep the wire format
    // compressed without changing what's stored at the final destinations:
    //
    //   upload   local_orig --gzip--> remote_tmp.gz --gunzip--> remote_orig
    //   download remote_orig --gzip--> remote_tmp.gz --gunzip--> local_orig
    //
    // The client-side gzip happens in-memory over the SFTP file stream (see
    // `SftpBackend::upload_file_gz` / `download_file_gz`), so no local tmp
    // file is needed. The remote side needs a tmp file because we drive the
    // (de)compression via `ssh exec`, which can't stream into a pre-opened
    // SFTP handle — it has to read from a path.
    //
    // Remote tmp paths use a per-call random token to avoid collisions
    // between concurrent transfers. They live under `/tmp` (overridable via
    // `$TMPDIR` on the remote, which `mktemp` honours).

    /// Download a remote file into `local_path`.
    ///
    /// See [`crate::transfer::sftp_download_impl`] for the gzip/tmp staging
    /// flow. This is a thin wrapper that supplies the shared fields as a
    /// [`SftpTransferHandle`].
    pub async fn sftp_download(&self, remote_path: &str, local_path: &str) -> anyhow::Result<()> {
        let backend = SftpTransferHandle {
            handle: self.handle.clone(),
            sftp_session: self.sftp_session.clone(),
            event_tx: Some(self.event_tx.clone()),
            control: None,
        };
        crate::transfer::sftp_download_impl(&backend, remote_path, local_path).await
    }

    /// Upload a local file into `remote_path`.
    ///
    /// See [`crate::transfer::sftp_upload_impl`] for the gzip/tmp staging
    /// flow. This is a thin wrapper that supplies the shared fields as a
    /// [`SftpTransferHandle`].
    pub async fn sftp_upload(&self, local_path: &str, remote_path: &str) -> anyhow::Result<()> {
        let backend = SftpTransferHandle {
            handle: self.handle.clone(),
            sftp_session: self.sftp_session.clone(),
            event_tx: Some(self.event_tx.clone()),
            control: None,
        };
        crate::transfer::sftp_upload_impl(&backend, local_path, remote_path).await
    }

    // -----------------------------------------------------------------------
    // In-flight transfer task tracking
    // -----------------------------------------------------------------------

    /// Spawn a transfer task (download / upload / delete) on the shared
    /// `TOKIO` runtime and track its [`AbortHandle`] so that `Command::Close`
    /// can cancel it.
    ///
    /// Each transfer task holds its own [`SftpTransferHandle`] (with `Arc`
    /// clones of the SSH handle + SFTP session cache + event sink), so without
    /// explicit cancellation the SSH connection would stay alive — and the
    /// transfers would keep streaming / opening new SFTP channels — until they
    /// finished on their own, even after the user closed the terminal.
    ///
    /// Tracked handles are aborted (a no-op if the task already completed) and
    /// drained in the `Command::Close` arm of the SSH event loop. We don't
    /// auto-unregister on natural completion because `AbortHandle` exposes no
    /// `is_finished` check; this is fine in practice since the vec is bounded
    /// by the number of transfers a session kicks off (typically small) and is
    /// fully cleared on close.
    pub(crate) fn spawn_transfer<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let join = TOKIO.spawn(future);
        let abort = join.abort_handle();
        self.transfer_tasks.lock().push(abort);
    }

    /// Build the borrowed transfer handle for one SFTP operation.
    ///
    /// `control` carries the user's pause/cancel intent plus the live
    /// byte/stage mirror; `None` for operations the UI doesn't expose controls
    /// for (delete / rename / mkdir / edit), which have no streaming loop.
    pub(crate) fn sftp_transfer_handle(
        &self,
        control: Option<Arc<crabport_sftp::TransferControl>>,
    ) -> crate::transfer::SftpTransferHandle {
        crate::transfer::SftpTransferHandle {
            handle: self.handle.clone(),
            sftp_session: self.sftp_session.clone(),
            event_tx: Some(self.event_tx.clone()),
            control,
        }
    }
}

// ---------------------------------------------------------------------------
// CrabPortTunnel — borrow this tab's existing SSH session for tunneling
// ---------------------------------------------------------------------------
//
// `SshBackend` already owns a live, authenticated `russh` `Handle` (shared
// with the terminal / SFTP / monitor subsystems via `Arc<TokioMutex<...>>`),
// so the tunnel implementation is just: hand out a clone of that `Arc`, report
// the shared monitor status, and expose the reverse-forward registry. Tunnels
// started this way share the tab's lifecycle — closing the tab should call
// `TunnelManager::stop_all`.

#[async_trait::async_trait]
impl CrabPortTunnel for SshBackend {
    async fn handle(&self) -> Option<Arc<TokioMutex<client::Handle<SshHandler>>>> {
        self.handle.lock().await.clone()
    }

    fn status(&self) -> RemoteStatus {
        self.monitor.read().status
    }

    fn reverse_registry(&self) -> Arc<ReverseForwardRegistry> {
        // `ReverseForwardRegistry` is `Default + Clone` over an inner `Arc`,
        // so `Arc::new(self.reverse_registry.clone())` produces a cheap
        // shared handle to the same underlying map.
        Arc::new(self.reverse_registry.clone())
    }
}
