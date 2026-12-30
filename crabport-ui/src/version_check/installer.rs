//! Cross-platform in-place self-update installation and restart handoff.
//!
//! - **macOS**: mounts the `.dmg` read-only via `hdiutil`, copies `CrabPort.app` via `ditto`,
//!   verifies its code signature via `codesign --verify --deep --strict`, atomically swaps it with
//!   the running bundle via `renamex_np(..., RENAME_SWAP)`, and spawns a detached helper that
//!   waits for the current PID to exit before running `open <bundle>`.
//! - **Linux**: replaces `$APPIMAGE` atomically via `rename` after preserving permissions and
//!   verifying the ELF header, then spawns a detached shell helper (with AppImage env scrubbed)
//!   that waits for the current PID to exit and `exec`s the new AppImage.
//! - **Windows**: extracts `CrabPort.exe` from the downloaded `.zip`, verifies its `MZ` header,
//!   renames the running `CrabPort.exe` to `CrabPort.exe.old`, moves the new binary into place,
//!   and spawns `CrabPort.exe --post-update-wait-pid <pid>` so the new process waits for the old
//!   instance to release its single-instance lock and cleans up `.old`.

use std::path::{Path, PathBuf};

use tempfile::{Builder, NamedTempFile};

/// Internal CLI flag passed to the newly launched executable after a Windows self-update so it
/// waits for the old process to exit and removes the `.old` backup before acquiring the
/// single-instance lock.
pub const POST_UPDATE_WAIT_PID_ARG: &str = "--post-update-wait-pid";

/// A detected writable installation location that supports in-place self-update.
#[derive(Debug, Clone)]
pub struct UpdateTarget {
    path: PathBuf,
}

impl UpdateTarget {
    /// Detects whether the current running CrabPort binary supports in-place self-update.
    pub fn detect() -> Option<Self> {
        detect_installed_path().map(|path| Self { path })
    }

    /// Creates a staged temporary file in the same directory as the target so atomic rename/swap
    /// stays on the same filesystem.
    pub fn stage_file(&self) -> Result<NamedTempFile, String> {
        let dir = self
            .path
            .parent()
            .ok_or_else(|| "cannot determine installation directory".to_string())?;
        let mut builder = Builder::new();
        builder.prefix(".crabport-update-");
        #[cfg(target_os = "macos")]
        builder.suffix(".dmg");
        #[cfg(target_os = "linux")]
        builder.suffix(".AppImage");
        #[cfg(target_os = "windows")]
        builder.suffix(".zip");

        builder
            .tempfile_in(dir)
            .map_err(|e| format!("cannot create staging file in {}: {e}", dir.display()))
    }

    /// Installs the verified `package` over the current application and launches the detached
    /// restart helper. On success, the caller should release its single-instance lock and quit
    /// the current process immediately.
    pub fn install_and_spawn_restart(self, package: NamedTempFile) -> Result<(), String> {
        package
            .as_file()
            .sync_all()
            .map_err(|e| format!("failed to flush downloaded package: {e}"))?;
        install_platform(&self.path, package)
    }
}

/// Runs early in `main()` before single-instance lock acquisition.
///
/// On Windows, waits for the previous PID (when `--post-update-wait-pid <pid>` is passed) and
/// removes any leftover `CrabPort.exe.old` binary left behind by an earlier self-update.
pub fn handle_post_update_startup(args: &[String]) {
    if let Some(pos) = args.iter().position(|a| a == POST_UPDATE_WAIT_PID_ARG)
        && let Some(pid_str) = args.get(pos + 1)
        && let Ok(pid) = pid_str.parse::<u32>()
    {
        wait_for_process_exit(pid, 15_000);
    }

    #[cfg(target_os = "windows")]
    cleanup_windows_old_binary();
}

/// Waits up to `timeout_ms` milliseconds for the process with ID `pid` to exit.
fn wait_for_process_exit(pid: u32, timeout_ms: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        if let Ok(handle) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            unsafe {
                let _ = WaitForSingleObject(handle, timeout_ms);
                let _ = CloseHandle(handle);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (pid, timeout_ms);
    }
}

#[cfg(target_os = "windows")]
fn cleanup_windows_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = windows_old_exe_path(&exe);
    if !old.exists() {
        return;
    }
    for _ in 0..10 {
        match std::fs::remove_file(&old) {
            Ok(()) => return,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(120)),
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn windows_old_exe_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

#[cfg(unix)]
fn is_dir_writable(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn access(path: *const std::ffi::c_char, mode: std::ffi::c_int) -> std::ffi::c_int;
    }
    const W_OK: std::ffi::c_int = 2;
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe { access(c_path.as_ptr(), W_OK) == 0 }
}

// ---------------------------------------------------------------------------
// macOS (.dmg -> .app atomic RENAME_SWAP)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
fn detect_installed_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    if bundle.extension().is_none_or(|ext| ext != "app") {
        return None;
    }
    if bundle.join("Contents/MacOS/CrabPort") != exe {
        return None;
    }
    // Never attempt to overwrite an App Translocation mount or read-only volume.
    if bundle.to_string_lossy().contains("/AppTranslocation/") {
        return None;
    }
    let parent = bundle.parent()?;
    if !is_dir_writable(parent) {
        return None;
    }
    Some(bundle.to_owned())
}

#[cfg(target_os = "macos")]
fn install_platform(target: &Path, package: NamedTempFile) -> Result<(), String> {
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    fn run_checked(cmd: &mut Command) -> Result<(), String> {
        let name = cmd.get_program().to_string_lossy().into_owned();
        let output = cmd
            .output()
            .map_err(|e| format!("failed to run {name}: {e}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.is_empty() {
                Err(format!("{name} failed ({})", output.status))
            } else {
                Err(format!("{name} failed: {detail}"))
            }
        }
    }

    struct MountGuard(PathBuf);
    impl Drop for MountGuard {
        fn drop(&mut self) {
            let ok = Command::new("/usr/bin/hdiutil")
                .args([
                    OsStr::new("detach"),
                    OsStr::new("-quiet"),
                    self.0.as_os_str(),
                ])
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                let _ = Command::new("/usr/bin/hdiutil")
                    .args([
                        OsStr::new("detach"),
                        OsStr::new("-force"),
                        OsStr::new("-quiet"),
                        self.0.as_os_str(),
                    ])
                    .status();
            }
        }
    }

    let parent = target
        .parent()
        .ok_or_else(|| "cannot find parent directory of app bundle".to_string())?;
    let mount_dir =
        tempfile::tempdir().map_err(|e| format!("failed to create mount dir: {e}"))?;
    let staging_dir = tempfile::tempdir_in(parent)
        .map_err(|e| format!("failed to create staging dir in {}: {e}", parent.display()))?;
    let staged_app = staging_dir.path().join("CrabPort.app");

    run_checked(Command::new("/usr/bin/hdiutil").args([
        OsStr::new("attach"),
        OsStr::new("-readonly"),
        OsStr::new("-nobrowse"),
        OsStr::new("-noautoopen"),
        OsStr::new("-mountpoint"),
        mount_dir.path().as_os_str(),
        package.path().as_os_str(),
    ]))?;
    let mount_guard = MountGuard(mount_dir.path().to_path_buf());

    let mounted_app = mount_dir.path().join("CrabPort.app");
    if !mounted_app.is_dir() {
        return Err("downloaded DMG does not contain CrabPort.app".into());
    }
    run_checked(Command::new("/usr/bin/ditto").arg(&mounted_app).arg(&staged_app))?;
    drop(mount_guard);

    run_checked(
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(&staged_app),
    )?;

    // Atomically exchange staged CrabPort.app and installed CrabPort.app on APFS/HFS+.
    unsafe extern "C" {
        fn renamex_np(
            from: *const std::ffi::c_char,
            to: *const std::ffi::c_char,
            flags: std::ffi::c_uint,
        ) -> std::ffi::c_int;
    }
    const RENAME_SWAP: std::ffi::c_uint = 0x0000_0002;
    let c_new = CString::new(staged_app.as_os_str().as_bytes())
        .map_err(|_| "invalid staged app path".to_string())?;
    let c_old = CString::new(target.as_os_str().as_bytes())
        .map_err(|_| "invalid target app path".to_string())?;

    let swap_rc = unsafe { renamex_np(c_new.as_ptr(), c_old.as_ptr(), RENAME_SWAP) };
    if swap_rc != 0 {
        let err = std::io::Error::last_os_error();
        // Fallback for filesystems without RENAME_SWAP (e.g. exFAT / network volumes).
        let backup = staging_dir.path().join("CrabPort-old.app");
        std::fs::rename(target, &backup)
            .map_err(|e| format!("failed to replace app bundle ({err}; fallback {e})"))?;
        if let Err(e) = std::fs::rename(&staged_app, target) {
            let _ = std::fs::rename(&backup, target);
            return Err(format!("failed to move new app bundle into place: {e}"));
        }
    }
    // `staging_dir` now contains the previous bundle and cleans it up on drop.
    drop(staging_dir);

    let mut restart = Command::new("/bin/sh");
    restart
        .arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; open \"$2\"")
        .arg("crabport-restart")
        .arg(std::process::id().to_string())
        .arg(target)
        .process_group(0);
    restart
        .spawn()
        .map_err(|e| format!("update installed, but failed to relaunch: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Linux (.AppImage atomic rename + scrubbed exec)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn detect_installed_path() -> Option<PathBuf> {
    let raw = std::env::var_os("APPIMAGE")?;
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    if !path.is_file() {
        return None;
    }
    let parent = path.parent()?;
    if !is_dir_writable(parent) {
        return None;
    }
    Some(path)
}

#[cfg(target_os = "linux")]
fn install_platform(target: &Path, package: NamedTempFile) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    let mut header = [0u8; 4];
    let mut f = package.as_file();
    f.seek(SeekFrom::Start(0))
        .and_then(|_| f.read_exact(&mut header))
        .map_err(|e| format!("failed to read downloaded AppImage header: {e}"))?;
    if &header != b"\x7fELF" {
        return Err("downloaded file is not a valid AppImage binary".into());
    }

    let parent = target
        .parent()
        .ok_or_else(|| "cannot find AppImage parent directory".to_string())?;
    let mut perms = std::fs::metadata(target)
        .map_err(|e| format!("failed to read AppImage permissions: {e}"))?
        .permissions();
    perms.set_mode(perms.mode() | 0o100);
    package
        .as_file()
        .set_permissions(perms)
        .map_err(|e| format!("failed to set AppImage permissions: {e}"))?;
    package
        .persist(target)
        .map_err(|e| format!("failed to replace AppImage: {}", e.error))?;

    let mut restart = Command::new("/bin/sh");
    restart
        .arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.1; done; exec \"$2\"")
        .arg("crabport-restart")
        .arg(std::process::id().to_string())
        .arg(target)
        .current_dir(parent)
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .env_remove("ARGV0")
        .env_remove("OWD")
        .process_group(0);

    if let (Some(appdir), Some(ld_path)) = (
        std::env::var_os("APPDIR").map(PathBuf::from),
        std::env::var_os("LD_LIBRARY_PATH"),
    ) {
        let filtered = std::env::split_paths(&ld_path).filter(|p| !p.starts_with(&appdir));
        if let Ok(joined) = std::env::join_paths(filtered) {
            if joined.is_empty() {
                restart.env_remove("LD_LIBRARY_PATH");
            } else {
                restart.env("LD_LIBRARY_PATH", joined);
            }
        }
    }

    restart
        .spawn()
        .map_err(|e| format!("update installed, but failed to relaunch: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Windows (.zip -> CrabPort.exe rename-while-running + --post-update-wait-pid)
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
fn detect_installed_path() -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if !exe.is_file()
        || !exe
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let parent = exe.parent()?;
    // Probe directory writability cleanly (e.g. rejects non-elevated `Program Files`).
    let probe = Builder::new()
        .prefix(".crabport-write-check-")
        .tempfile_in(parent)
        .ok()?;
    drop(probe);
    Some(exe)
}

#[cfg(target_os = "windows")]
fn install_platform(target: &Path, package: NamedTempFile) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::process::Command;

    let parent = target
        .parent()
        .ok_or_else(|| "cannot find executable directory".to_string())?;
    let mut new_exe = Builder::new()
        .prefix(".crabport-new-")
        .suffix(".exe")
        .tempfile_in(parent)
        .map_err(|e| format!("failed to prepare extracted binary: {e}"))?;

    super::zip_extract::extract_file_from_zip(
        package.path(),
        "CrabPort.exe",
        new_exe.as_file_mut(),
    )?;
    new_exe
        .as_file()
        .sync_all()
        .map_err(|e| format!("failed to flush extracted executable: {e}"))?;

    // Verify PE header magic ("MZ").
    let mut magic = [0u8; 2];
    new_exe
        .as_file_mut()
        .seek(SeekFrom::Start(0))
        .and_then(|_| new_exe.as_file_mut().read_exact(&mut magic))
        .map_err(|e| format!("failed to read extracted executable header: {e}"))?;
    if &magic != b"MZ" {
        return Err("extracted CrabPort.exe is not a valid Windows executable".into());
    }

    let old_path = windows_old_exe_path(target);
    if old_path.exists() {
        let _ = std::fs::remove_file(&old_path);
    }

    // Windows permits renaming a running executable on the same volume.
    std::fs::rename(target, &old_path)
        .map_err(|e| format!("failed to move current executable aside: {e}"))?;
    if let Err(err) = new_exe.persist(target) {
        let _ = std::fs::rename(&old_path, target);
        return Err(format!("failed to place new executable: {}", err.error));
    }

    Command::new(target)
        .arg(POST_UPDATE_WAIT_PID_ARG)
        .arg(std::process::id().to_string())
        .spawn()
        .map_err(|e| format!("update installed, but failed to relaunch: {e}"))?;
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn detect_installed_path() -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn install_platform(_target: &Path, _package: NamedTempFile) -> Result<(), String> {
    Err("in-place self-update is not supported on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_old_exe_appends_old_suffix() {
        let p = Path::new("C:\\CrabPort\\CrabPort.exe");
        assert_eq!(
            windows_old_exe_path(p),
            PathBuf::from("C:\\CrabPort\\CrabPort.exe.old")
        );
    }
}
