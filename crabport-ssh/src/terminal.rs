use std::sync::Arc;

use async_broadcast::Receiver as BroadcastReceiver;

use crabport_sftp::CrabPortSftp;
use crabport_terminal::terminal::{
    BackendEvent, CrabPortMonitor, CrabPortTerminal, ExecCallback, ExecCancel, ExecOutput,
    RemoteMetrics, RemoteStatus, SftpTransferKind, SftpTransferStage, SftpTreeEntry,
};

use crate::TOKIO;
use crate::backend::{Command, SshBackend};

/// Synchronous [`std::io::Read`] adapter backed by a bounded Tokio channel.
///
/// Used by OS-native outbound virtual file drag (`IStream::Read` on Explorer's
/// background copy thread): dropping this reader closes the channel and
/// immediately aborts the remote SFTP transfer.
struct SftpStreamReader {
    rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
    control: Arc<crabport_sftp::TransferControl>,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl SftpStreamReader {
    fn new(
        rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, String>>,
        control: Arc<crabport_sftp::TransferControl>,
    ) -> Self {
        Self {
            rx,
            control,
            buf: Vec::new(),
            pos: 0,
            eof: false,
        }
    }

    fn cancelled_err() -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "transfer cancelled")
    }
}

impl std::io::Read for SftpStreamReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.control.is_cancelled() {
            self.eof = true;
            return Err(Self::cancelled_err());
        }
        if out.is_empty() || self.eof {
            return Ok(0);
        }
        while self.pos >= self.buf.len() {
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => {
                    if self.control.is_cancelled() {
                        self.eof = true;
                        return Err(Self::cancelled_err());
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    self.buf = chunk;
                    self.pos = 0;
                }
                Some(Err(msg)) => {
                    self.eof = true;
                    if self.control.is_cancelled() {
                        return Err(Self::cancelled_err());
                    }
                    return Err(std::io::Error::other(msg));
                }
                None => {
                    self.eof = true;
                    if self.control.is_cancelled() {
                        return Err(Self::cancelled_err());
                    }
                    return Ok(0);
                }
            }
        }
        let avail = self.buf.len() - self.pos;
        let to_copy = avail.min(out.len());
        out[..to_copy].copy_from_slice(&self.buf[self.pos..self.pos + to_copy]);
        self.pos += to_copy;
        Ok(to_copy)
    }
}

impl CrabPortTerminal for SshBackend {
    fn write(&self, data: &[u8]) {
        let _ = self.command_tx.try_send(Command::Write(data.to_vec()));
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.command_tx.try_send(Command::Resize(cols, rows));
    }

    fn close(&self) {
        let _ = self.command_tx.try_send(Command::Close);
    }

    fn subscribe(&self) -> BroadcastReceiver<BackendEvent> {
        self.event_tx.new_receiver()
    }

    fn as_monitor(&self) -> Option<&dyn CrabPortMonitor> {
        Some(self)
    }

    fn allow_sftp(&self) -> bool {
        true
    }

    fn allow_tunnels(&self) -> bool {
        true
    }

    fn refresh_history(&self) {
        let handle = self.handle.clone();
        let event_tx = self.event_tx.clone();
        TOKIO.spawn(async move {
            // Acquire the shared SSH handle. If the session isn't ready yet
            // (still connecting), bail silently — the caller can refresh
            // again once the connection is up.
            let hg = handle.lock().await;
            let Some(h) = hg.as_ref() else {
                return;
            };
            let h = h.lock().await;

            // Pick the most-likely shell history file. We try zsh first
            // (extended format) then bash (plain lines) then a generic
            // `~/.history`. The remote shell writes to its own file as
            // commands run, so this is reasonably live.
            //
            // We keep the command small and POSIX-portable: `for f in ...`
            // loops aren't universally available in non-interactive sh,
            // so we use explicit `[ -r ] && tail` fallbacks.
            //
            // `tail -n 500` keeps the transfer bounded to the *recent*
            // history (the panel caps at `MAX_COMMAND_HISTORY` anyway) and
            // avoids pulling a multi-megabyte `~/.zsh_history` over the
            // wire on every Enter-triggered resync. `tail -n` is supported
            // by GNU coreutils, BSD and busybox.
            let cmd = "f=$HOME/.zsh_history; [ -r \"$f\" ] || f=$HOME/.bash_history; \
                 [ -r \"$f\" ] || f=$HOME/.history; \
                 [ -r \"$f\" ] && tail -n 500 \"$f\"";
            let Some(raw) = crate::monitor::exec_and_read(&h, cmd).await else {
                return;
            };
            let cmds = parse_shell_history(&raw);
            let _ = event_tx.broadcast(BackendEvent::HistoryLoaded(cmds)).await;
        });
    }

    fn sftp_entries(&self) -> Option<Arc<Vec<crabport_sftp::FileEntry>>> {
        self.sftp_entries.read().clone()
    }

    fn sftp_cwd(&self) -> Option<Arc<String>> {
        self.sftp_cwd.read().clone()
    }

    fn sftp_navigate(&self, path: &str) {
        let handle = self.handle.clone();
        let entries = self.sftp_entries.clone();
        let cwd = self.sftp_cwd.clone();
        let sftp_session = self.sftp_session.clone();
        let event_tx = self.event_tx.clone();
        let path = path.to_string();
        TOKIO.spawn(async move {
            // Reuse the cached SFTP session if we still have one. Only
            // (re)connect when the cache is empty — e.g. on the very first
            // navigate after a connect that didn't establish SFTP, or after
            // the session was dropped following an error. This avoids paying
            // the ~24ms SFTP handshake on every directory change.
            let sftp = {
                let mut guard = sftp_session.lock().await;
                if guard.is_none() {
                    let hg = handle.lock().await;
                    let Some(h) = hg.as_ref() else {
                        return;
                    };
                    let h = h.lock().await;
                    match crabport_sftp::SftpBackend::connect(&*h).await {
                        Ok(s) => *guard = Some(s),
                        Err(e) => {
                            tracing::warn!("SFTP navigate: connect failed ({e})");
                            return;
                        }
                    }
                }
                // Take the session out of the cache for the duration of this
                // operation so concurrent navigations don't fight over the
                // same channel. We put it back (or drop it on error) below.
                guard.take().expect("just ensured Some")
            };

            // Resolve the target path
            let resolved = match sftp.canonicalize(&path).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("SFTP navigate: canonicalize '{}' failed ({e})", path);
                    let _ = event_tx
                        .broadcast(BackendEvent::SftpTransferFinished {
                            kind: SftpTransferKind::Navigate,
                            success: false,
                            message: format!("{path}: {e}"),
                        })
                        .await;
                    // Drop the session — the channel may be dead.
                    let _ = sftp.close().await;
                    return;
                }
            };
            match sftp.read_dir(&resolved).await {
                Ok(dir_entries) => {
                    *entries.write() = Some(Arc::new(dir_entries));
                    *cwd.write() = Some(Arc::new(resolved));
                    // Return the live session to the cache.
                    *sftp_session.lock().await = Some(sftp);
                }
                Err(e) => {
                    tracing::warn!("SFTP navigate: read_dir failed ({e})");
                    let _ = event_tx
                        .broadcast(BackendEvent::SftpTransferFinished {
                            kind: SftpTransferKind::Navigate,
                            success: false,
                            message: format!("{resolved}: {e}"),
                        })
                        .await;
                    let _ = sftp.close().await;
                }
            }
        });
    }

    fn sftp_download(&self, remote_path: &str, local_path: &str) {
        // No caller-supplied control: the transfer still runs, it just isn't
        // pause/cancel-able from the panel (legacy fire-and-forget path).
        self.sftp_download_controlled(
            remote_path,
            local_path,
            crabport_sftp::TransferControl::new(),
        );
    }

    fn sftp_download_controlled(
        &self,
        remote_path: &str,
        local_path: &str,
        control: Arc<crabport_sftp::TransferControl>,
    ) {
        let backend = self.sftp_transfer_handle(Some(control.clone()));
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        let local_path = local_path.to_string();
        self.spawn_transfer(async move {
            let result =
                crate::transfer::sftp_download_impl(&backend, &remote_path, &local_path).await;
            let (success, message) = match &result {
                Ok(()) => (true, format!("downloaded {local_path}")),
                Err(e) => (false, format!("download failed: {e}")),
            };
            control.finish(success, message.clone());
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Download,
                    success,
                    message,
                })
                .await;
        });
    }

    fn sftp_upload(&self, local_path: &str, remote_path: &str) {
        self.sftp_upload_controlled(
            local_path,
            remote_path,
            crabport_sftp::TransferControl::new(),
        );
    }

    fn sftp_upload_controlled(
        &self,
        local_path: &str,
        remote_path: &str,
        control: Arc<crabport_sftp::TransferControl>,
    ) {
        let backend = self.sftp_transfer_handle(Some(control.clone()));
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        let local_path = local_path.to_string();
        self.spawn_transfer(async move {
            let result =
                crate::transfer::sftp_upload_impl(&backend, &local_path, &remote_path).await;
            let (success, message) = match result {
                Ok(()) => (true, format!("uploaded {remote_path}")),
                Err(e) => (false, format!("upload failed: {e}")),
            };
            control.finish(success, message.clone());
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Upload,
                    success,
                    message,
                })
                .await;
        });
    }

    fn sftp_upload_batch(&self, items: &[(String, String)]) {
        self.sftp_upload_batch_controlled(items, crabport_sftp::TransferControl::new());
    }

    fn sftp_upload_batch_controlled(
        &self,
        items: &[(String, String)],
        control: Arc<crabport_sftp::TransferControl>,
    ) {
        let backend = self.sftp_transfer_handle(Some(control.clone()));
        let event_tx = self.event_tx.clone();
        let items = items.to_vec();
        self.spawn_transfer(async move {
            let result = crate::transfer::sftp_upload_batch_impl(&backend, &items).await;
            let (success, message) = match result {
                Ok(()) => (true, format!("uploaded {} files", items.len())),
                Err(e) => (false, format!("batch upload failed: {e}")),
            };
            control.finish(success, message.clone());
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Upload,
                    success,
                    message,
                })
                .await;
        });
    }

    fn sftp_download_stream_controlled(
        &self,
        remote_path: &str,
        control: Arc<crabport_sftp::TransferControl>,
    ) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, String>>(8);
        let backend = self.sftp_transfer_handle(Some(control.clone()));
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        let display_name = remote_path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&remote_path)
            .to_string();

        let control_for_reader = control.clone();
        self.spawn_transfer(async move {
            let result: anyhow::Result<()> = async {
                let sftp = backend.take_or_open_sftp().await?;
                let total = sftp
                    .metadata(&remote_path)
                    .await
                    .ok()
                    .and_then(|m| m.size)
                    .unwrap_or(0);
                control.set_stage(crabport_sftp::STAGE_TRANSFER);
                control.set_progress(0, total);
                let progress_cb = backend.make_byte_progress_cb(
                    SftpTransferKind::Download,
                    SftpTransferStage::Transfer,
                    display_name.clone(),
                    total,
                );
                let res = sftp
                    .download_file_stream(
                        &remote_path,
                        tx.clone(),
                        Some(progress_cb),
                        Some(&control),
                    )
                    .await
                    .map(|_| ());
                backend.return_sftp(sftp, res).await
            }
            .await;

            let (success, message) = match &result {
                Ok(()) => (true, display_name.clone()),
                Err(e) => {
                    let msg = e.to_string();
                    if !control.is_cancelled() {
                        let _ = tx.try_send(Err(msg.clone()));
                    }
                    (false, format!("download failed: {msg}"))
                }
            };
            drop(tx);
            control.finish(success, message.clone());
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Download,
                    success,
                    message,
                })
                .await;
        });

        Ok(Box::new(SftpStreamReader::new(rx, control_for_reader)))
    }

    fn sftp_list_tree(
        &self,
        remote_path: &str,
        root_name: &str,
    ) -> async_channel::Receiver<Result<Vec<SftpTreeEntry>, String>> {
        const MAX_ENTRIES: usize = 2000;
        const MAX_DEPTH: usize = 16;

        let (tx, rx) = async_channel::bounded(1);
        let backend = self.sftp_transfer_handle(None);
        let remote_root = remote_path.to_string();
        let root_name = root_name.to_string();

        self.spawn_transfer(async move {
            let outcome: anyhow::Result<Vec<SftpTreeEntry>> = async {
                let sftp = backend.take_or_open_sftp().await?;
                let mut entries = Vec::new();
                entries.push(SftpTreeEntry {
                    relative_path: root_name.clone(),
                    remote_path: remote_root.clone(),
                    is_dir: true,
                    size: None,
                    modified: None,
                });

                let mut stack: Vec<(String, String, usize)> = vec![(remote_root, root_name, 0)];
                let walk_res: anyhow::Result<()> = async {
                    while let Some((cur_remote, cur_rel, depth)) = stack.pop() {
                        if depth >= MAX_DEPTH || entries.len() >= MAX_ENTRIES {
                            continue;
                        }
                        let mut children = sftp.read_dir(&cur_remote).await?;
                        children.sort_by(|a, b| a.name.cmp(&b.name));
                        let mut subdirs = Vec::new();
                        for child in children {
                            if child.name == "." || child.name == ".." {
                                continue;
                            }
                            if entries.len() >= MAX_ENTRIES {
                                break;
                            }
                            let child_remote = if cur_remote.ends_with('/') {
                                format!("{cur_remote}{}", child.name)
                            } else {
                                format!("{cur_remote}/{}", child.name)
                            };
                            let child_rel = format!("{cur_rel}/{}", child.name);
                            entries.push(SftpTreeEntry {
                                relative_path: child_rel.clone(),
                                remote_path: child_remote.clone(),
                                is_dir: child.is_dir,
                                size: child.size,
                                modified: child.modified,
                            });
                            if child.is_dir {
                                subdirs.push((child_remote, child_rel, depth + 1));
                            }
                        }
                        // Push in reverse so top-down alphabetical order is preserved.
                        for sub in subdirs.into_iter().rev() {
                            stack.push(sub);
                        }
                    }
                    Ok(())
                }
                .await;

                backend.return_sftp(sftp, walk_res).await?;
                Ok(entries)
            }
            .await;

            let _ = tx.send(outcome.map_err(|e| e.to_string())).await;
        });

        rx
    }

    fn sftp_delete(&self, remote_path: &str) {
        // Reuse the SftpTransferHandle so we get the cached session + event
        // sink. There's no actual transfer, but we emit a `SftpTransferFinished`
        // so the existing UI finish handling (toolbar clear, overlay log)
        // applies. We use the Download kind arbitrarily — the message text
        // carries the real semantics.
        let backend = self.sftp_transfer_handle(None);
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        self.spawn_transfer(async move {
            let result = crate::transfer::sftp_delete_impl(&backend, &remote_path).await;
            let (success, message) = match result {
                Ok(()) => (true, format!("deleted {remote_path}")),
                Err(e) => (false, format!("delete failed: {e}")),
            };
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Delete,
                    success,
                    message,
                })
                .await;
        });
    }

    fn sftp_rename(&self, old_path: &str, new_path: &str) {
        let backend = self.sftp_transfer_handle(None);
        let event_tx = self.event_tx.clone();
        let old_path = old_path.to_string();
        let new_path = new_path.to_string();
        self.spawn_transfer(async move {
            let result = crate::transfer::sftp_rename_impl(&backend, &old_path, &new_path).await;
            let (success, message) = match result {
                Ok(()) => (true, format!("renamed {old_path} → {new_path}")),
                Err(e) => (false, format!("rename failed: {e}")),
            };
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Rename,
                    success,
                    message,
                })
                .await;
        });
    }

    fn sftp_open_in_editor(&self, remote_path: &str) {
        let backend = self.sftp_transfer_handle(None);
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        self.spawn_transfer(async move {
            let result = crate::transfer::sftp_edit_impl(&backend, &remote_path).await;
            // Only emit a Finished event on failure — success means the edit
            // session ended normally (user closed the editor or the 30-min
            // bound elapsed), which is silent per the product spec.
            if let Err(e) = result {
                let _ = event_tx
                    .broadcast(BackendEvent::SftpTransferFinished {
                        kind: SftpTransferKind::Edit,
                        success: false,
                        message: format!("edit failed: {e}"),
                    })
                    .await;
            }
        });
    }

    fn sftp_mkdir(&self, remote_path: &str) {
        // Reuse the SftpTransferHandle so we get the cached session + event
        // sink. There's no actual transfer, but we emit a `SftpTransferFinished`
        // so the existing UI finish handling (listing refresh on success,
        // toast on failure) applies.
        let backend = self.sftp_transfer_handle(None);
        let event_tx = self.event_tx.clone();
        let remote_path = remote_path.to_string();
        self.spawn_transfer(async move {
            let result = crate::transfer::sftp_mkdir_impl(&backend, &remote_path).await;
            let (success, message) = match result {
                Ok(()) => (true, format!("created directory {remote_path}")),
                Err(e) => (false, format!("mkdir failed: {e}")),
            };
            let _ = event_tx
                .broadcast(BackendEvent::SftpTransferFinished {
                    kind: SftpTransferKind::Mkdir,
                    success,
                    message,
                })
                .await;
        });
    }

    fn spawn_channel(
        &self,
        cols: u16,
        rows: u16,
    ) -> Option<std::sync::Arc<dyn crabport_terminal::terminal::CrabPortTerminal>> {
        // `new_channel_backend` is async (it awaits the SSH handle lock +
        // channel allocation on the tokio runtime). We can't await here, so
        // spawn it on TOKIO and return None — the caller polls via a oneshot.
        //
        // But the trait is sync. Instead, we use `try_send` on a tokio
        // blocking call: since the handle is behind a tokio mutex, we spawn
        // the async work on TOKIO and use a oneshot channel to get the result
        // back synchronously via `block_on`.
        //
        // Actually, the simplest correct approach: spawn on TOKIO, use a
        // std oneshot, and block on it via a tokio Enter guard. But blocking
        // on tokio from within tokio panics. Since this method is called
        // from the gpui main thread (not inside a tokio task), we can safely
        // use `TOKIO.block_on(...)`.
        let backend = TOKIO.block_on(self.new_channel_backend(cols, rows)).ok()?;
        Some(std::sync::Arc::new(backend))
    }

    fn allow_exec_capture(&self) -> bool {
        true
    }

    fn exec_capture(
        &self,
        command: &str,
        timeout: std::time::Duration,
        cancel: ExecCancel,
        done: ExecCallback,
    ) {
        let handle = self.handle.clone();
        let command = command.to_string();
        TOKIO.spawn(async move {
            // Reach the live `Handle` through the same guarded chain as
            // `refresh_history` — but hold the locks only for channel setup:
            // a captured command may run for minutes, and keeping the
            // session handle locked that long would stall the monitor, SFTP
            // navigation and new panes.
            let started = {
                let handle_guard = handle.lock().await;
                match handle_guard.as_ref() {
                    Some(inner) => {
                        let h = inner.lock().await;
                        Some(crate::monitor::start_exec_capture(&h, &command).await)
                    }
                    None => None,
                }
            };
            let ch = match started {
                None => {
                    done(ExecOutput {
                        output: "the SSH session is not connected".to_string(),
                        ..Default::default()
                    });
                    return;
                }
                Some(Err(err)) => {
                    done(ExecOutput {
                        output: err,
                        ..Default::default()
                    });
                    return;
                }
                Some(Ok(ch)) => ch,
            };
            done(crate::monitor::drain_exec_capture(ch, timeout, cancel).await);
        });
    }
}

impl CrabPortMonitor for SshBackend {
    fn status(&self) -> RemoteStatus {
        self.monitor.read().status
    }

    fn metrics(&self) -> RemoteMetrics {
        self.monitor.read().metrics.clone()
    }
}

impl Drop for SshBackend {
    fn drop(&mut self) {
        let _ = self.command_tx.try_send(Command::Close);
    }
}

// ---------------------------------------------------------------------------
// Shell-history parsing
// ---------------------------------------------------------------------------

/// Parse the contents of a shell history file into a list of commands,
/// most-recent-first (the file's natural order is oldest-first, so we
/// reverse at the end).
///
/// Handles both formats we are likely to encounter:
///
/// - **bash** (`~/.bash_history`): one command per line, no metadata.
/// - **zsh** (`~/.zsh_history`): `: <epoch>:<duration>;<command>`, where
///   `<command>` may itself contain embedded newlines (each continuation
///   line is a raw command line, not prefixed with `:`).
///
/// Lines that fail to parse (or are empty after trimming) are skipped.
/// The result is capped at [`MAX_HISTORY`] entries to keep the UI panel
/// responsive on hosts with very large history files.
const MAX_HISTORY: usize = 1000;

fn parse_shell_history(raw: &str) -> Vec<String> {
    let mut cmds: Vec<String> = Vec::new();
    // Accumulator for the current zsh multi-line command.
    let mut current: Option<String> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix(':') {
            // Looks like a zsh meta line: `: <ts>:<dur>;<command>`.
            // Find the first `;` *after* the second `:` so commands
            // containing `;` aren't split.
            if let Some(semicolon) = rest.find(';') {
                // Flush any in-progress multi-line command first.
                if let Some(c) = current.take() {
                    push_cmd(&mut cmds, c);
                }
                let cmd = rest[semicolon + 1..].to_string();
                current = Some(cmd);
                continue;
            }
            // Malformed meta line — treat as plain text below.
        }
        if let Some(c) = current.as_mut() {
            // Continuation of a multi-line zsh command.
            c.push('\n');
            c.push_str(line);
        } else {
            // Plain bash-style line.
            push_cmd(&mut cmds, line.to_string());
        }
    }
    if let Some(c) = current.take() {
        push_cmd(&mut cmds, c);
    }
    // File is oldest-first; the UI wants most-recent-first.
    cmds.reverse();
    if cmds.len() > MAX_HISTORY {
        cmds.truncate(MAX_HISTORY);
    }
    cmds
}

fn push_cmd(out: &mut Vec<String>, s: String) {
    let trimmed = s.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
}
