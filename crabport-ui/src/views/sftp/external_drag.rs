//! Bridge between GPUI's in-app SFTP file drags and `crabport-file-drag`'s
//! OS-native outbound drag-and-drop (Windows OLE `DoDragDrop`).
//!
//! When an active SFTP drag (`LocalFileDragValue`, SFTP-tab `SftpDragValue`,
//! or terminal-sidebar `views::panel::sftp::SftpDragValue`) crosses outside the
//! main window viewport while the left mouse button is still held:
//! 1. We immediately cancel GPUI's internal drag (`cx.stop_active_drag`) so
//!    the floating in-app chip disappears.
//! 2. We hand off to a foreground `cx.spawn` task that runs **outside** any
//!    `App` borrow on the main STA UI thread, so `DoDragDrop`'s nested Win32
//!    message loop can paint and animate TransferCenter with zero `RefCell`
//!    re-entrancy.
//! 3. For remote SFTP items, Explorer receives virtual file descriptors
//!    (`CFSTR_FILEDESCRIPTORW`) + lazy `IStream` handles backed by
//!    `CrabPortTerminal::sftp_download_stream_controlled`, and every dropped
//!    file is also registered in [`TransferCenter`] for live progress / pause /
//!    cancel feedback.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crabport_file_drag::{LocalDragFile, VirtualDragEntry, VirtualStreamFactory};
use crabport_terminal::terminal::{CrabPortTerminal, SftpTransferKind};
use gpui::*;

use super::drag::{DragFileItem, LocalFileDragValue, SftpDragValue};
use super::transfer_center::TransferCenter;
use crate::views::panel::sftp::SftpDragValue as SidebarSftpDragValue;
use crate::views::terminal::TerminalView;

/// Attach capture-phase `on_drag_move` listeners to the app root so dragging
/// SFTP files outside the window seamlessly promotes to an OS-native outbound
/// drag on supported platforms (Windows).
pub(crate) fn attach_external_sftp_drag(
    root: Stateful<Div>,
    transfers: Entity<TransferCenter>,
    active_terminal: Option<WeakEntity<TerminalView>>,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    if !crabport_file_drag::is_supported() {
        return root;
    }

    let guard = window
        .use_keyed_state("sftp-external-drag-guard", cx, |_, _| {
            Rc::new(Cell::new(false))
        })
        .read(cx)
        .clone();

    let guard_local = guard.clone();
    let guard_tab = guard.clone();
    let guard_sidebar = guard;
    let transfers_tab = transfers.clone();
    let transfers_sidebar = transfers;

    root.on_drag_move::<LocalFileDragValue>(move |event, window, cx| {
        if !should_promote_to_external_drag(&guard_local, &event.event, window) {
            return;
        }
        let items = event.drag(cx).items.clone();
        if items.is_empty() {
            return;
        }
        guard_local.set(true);
        cx.stop_active_drag(window);

        let guard_done = guard_local.clone();
        cx.spawn(async move |_cx| {
            let files: Vec<LocalDragFile> = items
                .into_iter()
                .map(|item| LocalDragFile {
                    path: PathBuf::from(item.path),
                    is_dir: item.is_dir,
                })
                .collect();
            if let Err(err) = crabport_file_drag::start_local_file_drag(&files) {
                tracing::warn!(error = %err, "outbound local file drag failed");
            }
            guard_done.set(false);
        })
        .detach();
    })
    .on_drag_move::<SftpDragValue>(move |event, window, cx| {
        if !should_promote_to_external_drag(&guard_tab, &event.event, window) {
            return;
        }
        let drag = event.drag(cx);
        let items = drag.items.clone();
        let terminal = drag.terminal.clone();
        if items.is_empty() {
            return;
        }
        let Some(backend) = resolve_backend(terminal.as_ref(), cx) else {
            return;
        };
        guard_tab.set(true);
        cx.stop_active_drag(window);
        launch_remote_external_drag(items, backend, transfers_tab.clone(), guard_tab.clone(), cx);
    })
    .on_drag_move::<SidebarSftpDragValue>(move |event, window, cx| {
        if !should_promote_to_external_drag(&guard_sidebar, &event.event, window) {
            return;
        }
        let items = event.drag(cx).items.clone();
        if items.is_empty() {
            return;
        }
        let Some(backend) = resolve_backend(active_terminal.as_ref(), cx) else {
            return;
        };
        guard_sidebar.set(true);
        cx.stop_active_drag(window);
        launch_remote_external_drag(
            items,
            backend,
            transfers_sidebar.clone(),
            guard_sidebar.clone(),
            cx,
        );
    })
}

fn should_promote_to_external_drag(
    guard: &Cell<bool>,
    event: &MouseMoveEvent,
    window: &Window,
) -> bool {
    if guard.get() || event.pressed_button != Some(MouseButton::Left) {
        return false;
    }
    !Bounds::new(Point::default(), window.viewport_size()).contains(&event.position)
}

fn resolve_backend(
    terminal: Option<&WeakEntity<TerminalView>>,
    cx: &App,
) -> Option<Arc<dyn CrabPortTerminal>> {
    let weak = terminal?;
    let entity = weak.upgrade()?;
    Some(entity.read(cx).backend_handle())
}

fn launch_remote_external_drag(
    items: Vec<DragFileItem>,
    backend: Arc<dyn CrabPortTerminal>,
    transfers: Entity<TransferCenter>,
    guard: Rc<Cell<bool>>,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        // Expand any dragged directories on the SFTP backend (bounded timeout)
        // so Windows Explorer receives the complete relative path tree in
        // `FILEGROUPDESCRIPTORW`. Pure file drags skip network I/O completely
        // and enter `DoDragDrop` immediately.
        let mut virtual_entries: Vec<VirtualDragEntry> = Vec::with_capacity(items.len());
        let mut remote_paths: Vec<String> = Vec::with_capacity(items.len());

        for item in items {
            if item.is_dir {
                let rx = backend.sftp_list_tree(&item.path, &item.name);
                let listed = smol::future::or(
                    async { rx.recv().await.ok().and_then(|r| r.ok()) },
                    async {
                        smol::Timer::after(Duration::from_secs(3)).await;
                        None
                    },
                )
                .await;
                if let Some(tree) = listed {
                    for node in tree {
                        virtual_entries.push(VirtualDragEntry {
                            relative_path: node.relative_path,
                            is_dir: node.is_dir,
                            size: node.size,
                            modified_secs: node.modified,
                        });
                        remote_paths.push(node.remote_path);
                    }
                } else {
                    tracing::warn!(
                        remote = %item.path,
                        "timed out expanding remote directory for outbound drag"
                    );
                }
            } else {
                virtual_entries.push(VirtualDragEntry {
                    relative_path: item.name,
                    is_dir: false,
                    size: item.size,
                    modified_secs: item.modified,
                });
                remote_paths.push(item.path);
            }
        }

        if virtual_entries.is_empty() {
            guard.set(false);
            return;
        }

        // Bridge transfer-job registrations from Explorer's COM background copy
        // thread back onto the GPUI foreground thread so every dropped file
        // appears live in TransferCenter (with pause/cancel support).
        let (job_tx, job_rx) =
            async_channel::unbounded::<(String, Arc<crabport_sftp::TransferControl>)>();
        let transfers_for_jobs = transfers.clone();
        cx.spawn(async move |cx| {
            while let Ok((label, control)) = job_rx.recv().await {
                let _ = cx.update(|cx| {
                    transfers_for_jobs.update(cx, |center, cx| {
                        center.start_job(SftpTransferKind::Download, label, control, cx);
                    });
                });
            }
        })
        .detach();

        let remote_paths = Arc::new(remote_paths);
        let factory: VirtualStreamFactory = Arc::new(move |idx, entry| {
            let remote = remote_paths.get(idx).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "drag entry index out of range")
            })?;
            let control = crabport_sftp::TransferControl::new();
            let label = entry
                .relative_path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(&entry.relative_path)
                .to_string();
            let _ = job_tx.try_send((label, control.clone()));
            backend.sftp_download_stream_controlled(remote, control)
        });

        // Runs on the main Win32 STA UI thread with NO active `App` borrow, so
        // `DoDragDrop`'s nested message loop repaints safely.
        if let Err(err) = crabport_file_drag::start_virtual_file_drag(virtual_entries, factory) {
            tracing::warn!(error = %err, "outbound virtual SFTP file drag failed");
        }
        guard.set(false);
    })
    .detach();
}
