//! Full-screen dual-panel SFTP file browser tab view.
//!
//! Replaces the placeholder single-panel rendering for `TabKind::Sftp`.
//! Mirrors the Termius-style dual-pane layout: local filesystem on the
//! left, remote (SFTP) filesystem on the right, each with its own path
//! bar, action buttons, virtual-list file table, multi-selection, context
//! menu, and drag-and-drop. The remote panel's SSH connection is driven
//! by a hidden `TerminalView` (passed in via `set_state` each render).

pub(crate) mod drag;
pub(crate) mod external_drag;
mod helpers;
pub(crate) mod pane;
mod panel;
pub mod toolbar;
pub mod transfer_center;
pub mod view;

pub use drag::{LocalFileDragValue, SftpDragValue};
pub(crate) use helpers::upload_picker_options;
pub use toolbar::render_transfers_toggle;
pub use transfer_center::{TransferCenter, TransferJob, TransferRecord, transfer_label};
pub use view::{PanelHost, SftpTabView};
