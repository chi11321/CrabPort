//! Installed-command discovery for filtering Blocks command completions to
//! executables and shell built-ins that actually exist on the current machine
//! (local host `PATH` or remote SSH host `$PATH`).

use std::collections::HashSet;
use std::fs;
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;

/// POSIX / bash / zsh / fish built-ins that exist inside interactive Unix
/// shells even when no standalone binary lives in `$PATH`.
const POSIX_SHELL_BUILTINS: &[&str] = &[
    "alias", "bg", "bind", "builtin", "cd", "clear", "command", "declare", "dirs", "echo", "eval",
    "exec", "exit", "export", "false", "fc", "fg", "hash", "help", "history", "jobs", "kill",
    "local", "popd", "printf", "pushd", "pwd", "read", "return", "set", "shift", "source", "test",
    "time", "trap", "true", "type", "typeset", "ulimit", "umask", "unalias", "unset", "wait",
    "which",
];

/// PowerShell / cmd.exe built-ins and standard PowerShell aliases that exist
/// in local Windows shells without a matching `.exe` in `PATH`.
#[cfg(windows)]
const WINDOWS_SHELL_BUILTINS: &[&str] = &[
    "alias", "cat", "cd", "clear", "cls", "copy", "cp", "curl", "del", "diff", "dir", "echo",
    "env", "exit", "help", "history", "kill", "ls", "man", "md", "mkdir", "move", "mv", "popd",
    "ps", "pushd", "pwd", "rd", "rm", "rmdir", "set", "sleep", "sort", "start", "tee", "type",
    "wget", "where",
];

/// Set of executable and built-in command names available on a host.
#[derive(Clone, Debug, Default)]
pub struct AvailableCommands {
    names: HashSet<String>,
    case_insensitive: bool,
}

impl AvailableCommands {
    /// Construct from an explicit list of command names.
    pub fn from_names(names: impl IntoIterator<Item = String>, case_insensitive: bool) -> Self {
        let mut set = HashSet::new();
        for name in names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if case_insensitive {
                set.insert(trimmed.to_ascii_lowercase());
            } else {
                set.insert(trimmed.to_string());
            }
        }
        Self {
            names: set,
            case_insensitive,
        }
    }

    /// True if `cmd` is installed (or a shell built-in) on this host.
    pub fn contains(&self, cmd: &str) -> bool {
        if self.case_insensitive {
            self.names.contains(&cmd.to_ascii_lowercase())
        } else {
            self.names.contains(cmd)
        }
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Iterate over all discovered command names on this host.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }

    /// Scan local `PATH` directories for runnable executables and merge the
    /// platform's shell built-ins.
    pub fn scan_local() -> Self {
        let mut names = HashSet::with_capacity(512);

        #[cfg(windows)]
        let case_insensitive = true;
        #[cfg(not(windows))]
        let case_insensitive = false;

        #[cfg(windows)]
        {
            for &b in WINDOWS_SHELL_BUILTINS {
                names.insert(b.to_string());
            }
            let pathext_raw = std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC".to_string());
            let exts: Vec<String> = pathext_raw
                .split(';')
                .filter_map(|s| {
                    let s = s.trim().trim_start_matches('.');
                    if s.is_empty() {
                        None
                    } else {
                        Some(s.to_ascii_lowercase())
                    }
                })
                .collect();

            if let Some(path_os) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path_os) {
                    let Ok(rd) = fs::read_dir(&dir) else {
                        continue;
                    };
                    for entry in rd.flatten() {
                        let path = entry.path();
                        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                            continue;
                        };
                        let ext_low = ext.to_ascii_lowercase();
                        if !exts.iter().any(|allowed| allowed == &ext_low) {
                            continue;
                        }
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                            && !stem.is_empty()
                        {
                            names.insert(stem.to_ascii_lowercase());
                        }
                    }
                }
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            for &b in POSIX_SHELL_BUILTINS {
                names.insert(b.to_string());
            }
            if let Some(path_os) = std::env::var_os("PATH") {
                for dir in std::env::split_paths(&path_os) {
                    let Ok(rd) = fs::read_dir(&dir) else {
                        continue;
                    };
                    for entry in rd.flatten() {
                        let path = entry.path();
                        let Ok(meta) = fs::metadata(&path) else {
                            continue;
                        };
                        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
                            continue;
                        }
                        if let Some(fname) = entry.file_name().to_str()
                            && !fname.is_empty()
                        {
                            names.insert(fname.to_string());
                        }
                    }
                }
            }
        }

        Self {
            names,
            case_insensitive,
        }
    }
}

static LOCAL_COMMANDS: OnceLock<RwLock<Option<Arc<AvailableCommands>>>> = OnceLock::new();

fn local_store() -> &'static RwLock<Option<Arc<AvailableCommands>>> {
    LOCAL_COMMANDS.get_or_init(|| RwLock::new(None))
}

/// Return the cached local host command set if already scanned, or scan on
/// demand if not yet warmed.
pub fn local_available_commands() -> Arc<AvailableCommands> {
    if let Some(existing) = local_store().read().clone() {
        return existing;
    }
    let scanned = Arc::new(AvailableCommands::scan_local());
    let mut guard = local_store().write();
    if let Some(existing) = guard.as_ref() {
        return existing.clone();
    }
    *guard = Some(scanned.clone());
    scanned
}

/// Pre-scan local `PATH` on a background thread so the first Blocks keystroke has
/// zero filesystem latency.
pub fn warm_local_available_commands() {
    if local_store().read().is_some() {
        return;
    }
    std::thread::Builder::new()
        .name("blocks-path-scan".to_string())
        .spawn(|| {
            let _ = local_available_commands();
        })
        .ok();
}

/// Force a fresh rescan of local `PATH` (e.g. if the user installs a new tool).
pub fn refresh_local_available_commands() -> Arc<AvailableCommands> {
    let scanned = Arc::new(AvailableCommands::scan_local());
    *local_store().write() = Some(scanned.clone());
    scanned
}

/// Portable POSIX shell command to list executables present in a remote SSH
/// host's login `$PATH`.
pub fn build_remote_commands_probe() -> &'static str {
    "sh -lc 'IFS=:; for d in $PATH; do [ -d \"$d\" ] && ls -1 \"$d\" 2>/dev/null; done' 2>/dev/null"
}

/// Parse newline-delimited executable names from [`build_remote_commands_probe`]
/// and merge POSIX shell built-ins.
pub fn parse_remote_commands_output(output: &str) -> AvailableCommands {
    let mut names = HashSet::with_capacity(512);
    for line in output.lines() {
        let name = line.trim();
        if name.is_empty()
            || name.len() > 64
            || name.contains('/')
            || name.contains(' ')
            || name.starts_with('.')
        {
            continue;
        }
        names.insert(name.to_string());
    }
    // Only merge POSIX built-ins if the probe returned at least one binary, so
    // an empty/failed probe stays `is_empty()` and triggers the graceful
    // unfiltered fallback.
    if !names.is_empty() {
        for &b in POSIX_SHELL_BUILTINS {
            names.insert(b.to_string());
        }
    }
    AvailableCommands {
        names,
        case_insensitive: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_commands_respects_case_sensitivity() {
        let win = AvailableCommands::from_names(vec!["Git".into(), "Cargo".into()], true);
        assert!(win.contains("git"));
        assert!(win.contains("GIT"));
        assert!(!win.contains("systemctl"));

        let unix = AvailableCommands::from_names(vec!["git".into(), "systemctl".into()], false);
        assert!(unix.contains("git"));
        assert!(unix.contains("systemctl"));
        assert!(!unix.contains("GIT"));
    }

    #[test]
    fn parse_remote_commands_output_extracts_binaries_and_posix_builtins() {
        let avail = parse_remote_commands_output("ls\ngit\ndocker\n\n/ignored/path\n.hidden\n");
        assert!(avail.contains("git"));
        assert!(avail.contains("docker"));
        assert!(avail.contains("cd"));
        assert!(avail.contains("export"));
        assert!(!avail.contains("brew"));
        assert!(!avail.contains(".hidden"));
    }

    #[test]
    fn parse_empty_remote_output_stays_empty_for_graceful_fallback() {
        let avail = parse_remote_commands_output("");
        assert!(avail.is_empty());
    }

    #[test]
    fn scan_local_discovers_common_shell_builtins() {
        let local = AvailableCommands::scan_local();
        assert!(!local.is_empty());
        assert!(local.contains("cd"));
        assert!(local.contains("echo"));
    }
}
