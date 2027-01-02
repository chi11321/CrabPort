//! OS-native outbound file drag-and-drop for CrabPort.
//!
//! Isolated in its own crate so it can be replaced or removed cleanly once
//! upstream GPUI implements cross-platform outbound file drags and async
//! file promises (`NSFilePromiseProvider` / Win32 `CFSTR_FILEDESCRIPTORW`).
//!
//! Currently implemented on **Windows** via Win32 OLE `DoDragDrop`:
//! - [`start_local_file_drag`] uses `CF_HDROP` for real on-disk files/folders.
//! - [`start_virtual_file_drag`] uses `CFSTR_FILEDESCRIPTORW` +
//!   `CFSTR_FILECONTENTS` (`IStream`) + `IDataObjectAsyncCapability` so
//!   Windows Explorer copies remote SFTP files on its own background thread
//!   with native copy progress UI and zero temporary files on disk.
//!
//! Non-Windows platforms compile cleanly and report [`DragOutcome::Unsupported`].

#[cfg(target_os = "windows")]
mod windows;

use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;

/// One local on-disk file or directory to hand to the OS as an outbound drag.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDragFile {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// One remote / virtual file or directory entry advertised to the OS drop
/// target via `CFSTR_FILEDESCRIPTORW`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualDragEntry {
    /// Relative path inside the target folder (e.g. `"report.pdf"` or
    /// `"logs\\app.log"`). Forward slashes are normalized to backslashes on
    /// Windows automatically.
    pub relative_path: String,
    /// `true` for a directory entry, `false` for a regular file.
    pub is_dir: bool,
    /// Optional known byte size (enables accurate Windows Explorer progress
    /// bars and free-space checks).
    pub size: Option<u64>,
    /// Optional modification time as a Unix timestamp in seconds.
    pub modified_secs: Option<i64>,
}

/// Lazily opens a streaming reader for a virtual file entry **only after**
/// the user drops onto an external target (e.g. Windows Explorer / Desktop).
///
/// The factory is invoked on the OS drop target's copy thread (when async
/// capability is accepted) and receives the entry index and metadata.
pub type VirtualStreamFactory =
    Arc<dyn Fn(usize, &VirtualDragEntry) -> std::io::Result<Box<dyn Read + Send>> + Send + Sync>;

/// Result of an outbound OS drag session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragOutcome {
    /// The OS drop target accepted the drop (synchronously or asynchronously).
    Dropped,
    /// The user cancelled the drag (Esc / right-click / invalid drop target).
    Cancelled,
    /// Outbound native drag is not implemented on this OS yet.
    Unsupported,
}

/// Returns `true` if native outbound file drag is implemented on this OS.
pub const fn is_supported() -> bool {
    cfg!(target_os = "windows")
}

/// Returns `true` while an outbound OS drag session initiated by this crate
/// (e.g. Win32 `DoDragDrop`) is currently running.
///
/// Callers that also act as OS drop targets (`on_drop::<ExternalPaths>`) can
/// check this flag so dragging back over the source window never triggers a
/// self-upload or gets a drop-zone overlay stuck.
pub fn is_external_drag_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::is_external_drag_active()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Start an OS-native outbound drag for existing local files/directories.
///
/// **Threading**: Must be called on the main UI / OLE STA thread, and MUST NOT
/// be called while GPUI's `App` state is borrowed (schedule via an async
/// foreground task outside `cx.update(...)` so `DoDragDrop`'s nested Win32
/// message loop can repaint without re-entrancy panics).
pub fn start_local_file_drag(files: &[LocalDragFile]) -> Result<DragOutcome> {
    if files.is_empty() {
        return Ok(DragOutcome::Cancelled);
    }
    #[cfg(target_os = "windows")]
    {
        windows::start_local_file_drag(files)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = files;
        Ok(DragOutcome::Unsupported)
    }
}

/// Start an OS-native outbound drag for virtual/remote files (e.g. SFTP
/// entries) whose bytes are streamed on demand after the user drops.
///
/// **Threading**: Same STA / non-borrowed-App requirement as
/// [`start_local_file_drag`].
pub fn start_virtual_file_drag(
    entries: Vec<VirtualDragEntry>,
    open_stream: VirtualStreamFactory,
) -> Result<DragOutcome> {
    if entries.is_empty() {
        return Ok(DragOutcome::Cancelled);
    }
    #[cfg(target_os = "windows")]
    {
        windows::start_virtual_file_drag(entries, open_stream)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (entries, open_stream);
        Ok(DragOutcome::Unsupported)
    }
}

/// Normalize a virtual relative path for Windows `FILEDESCRIPTORW::cFileName`:
/// - replaces `/` with `\`
/// - strips leading `\` and `.` / `..` traversal components so a remote name
///   can never escape the drop destination directory.
pub(crate) fn sanitize_relative_path(raw: &str) -> String {
    let mut parts = Vec::new();
    for seg in raw.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." || s == ".." {
            continue;
        }
        // Replace characters illegal in Windows filenames (`<>:"|?*` and control chars).
        let cleaned: String = s
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0'..='\x1f' => '_',
                other => other,
            })
            .collect();
        if !cleaned.is_empty() {
            parts.push(cleaned);
        }
    }
    parts.join("\\")
}

/// Convert a Unix timestamp (seconds since 1970-01-01 UTC) to a Windows
/// `FILETIME` 64-bit count of 100-nanosecond intervals since 1601-01-01 UTC.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn unix_secs_to_filetime_u64(unix_secs: i64) -> Option<u64> {
    const WINDOWS_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    const TICKS_PER_SEC: u64 = 10_000_000;
    let shifted = unix_secs.checked_add(WINDOWS_EPOCH_DIFF_SECS)?;
    if shifted < 0 {
        return None;
    }
    (shifted as u64).checked_mul(TICKS_PER_SEC)
}

#[cfg(test)]
mod tests {
    use super::{sanitize_relative_path, unix_secs_to_filetime_u64};

    #[test]
    fn sanitizes_relative_paths_and_blocks_traversal() {
        assert_eq!(sanitize_relative_path("report.pdf"), "report.pdf");
        assert_eq!(
            sanitize_relative_path("/logs/2027/app.log"),
            "logs\\2027\\app.log"
        );
        assert_eq!(
            sanitize_relative_path("../../etc/passwd"),
            "etc\\passwd"
        );
        assert_eq!(
            sanitize_relative_path("dir/bad:name?.txt"),
            "dir\\bad_name_.txt"
        );
    }

    #[test]
    fn converts_unix_timestamp_to_windows_filetime() {
        // 1970-01-01T00:00:00Z
        assert_eq!(unix_secs_to_filetime_u64(0), Some(116_444_736_000_000_000));
        // 2024-01-01T00:00:00Z (1704067200)
        assert_eq!(
            unix_secs_to_filetime_u64(1_704_067_200),
            Some(133_485_408_000_000_000)
        );
    }
}
