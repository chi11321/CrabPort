//! Shell text helpers shared by the execution tools.

/// Prefix a captured command with `cd <dir> &&` when the shell has reported
/// an anchored working directory.
///
/// An out-of-band command starts in the login shell's directory (usually
/// `$HOME`), not where the user's terminal is — so without this a `ls` would
/// list the wrong directory. A visible run needs no prefix: it is typed into
/// the very shell the user is looking at.
///
/// Leading `~` / `~/` is left unquoted so the remote POSIX shell expands it
/// to `$HOME` (whereas `cd '~'` looks for a literal directory named `~`), while
/// any suffix after `~/` remains single-quoted. Unanchored prompt basenames
/// (e.g. `crabport` from `[user@host crabport]$`, or `.` / `..`) are skipped
/// because an out-of-band shell cannot resolve them reliably.
pub fn with_cwd(command: &str, cwd: Option<&str>) -> String {
    match cwd.and_then(format_cd_target) {
        Some(target) => format!("cd {target} && {command}"),
        None => command.to_string(),
    }
}

/// Format an anchored directory path as a shell `cd` operand, returning `None`
/// for empty or relative paths that cannot be resolved from a fresh shell.
fn format_cd_target(dir: &str) -> Option<String> {
    if dir == "~" {
        return Some("~".to_string());
    }
    if let Some(rest) = dir.strip_prefix("~/") {
        let tail = rest.trim_start_matches('/');
        return if tail.is_empty() {
            Some("~".to_string())
        } else {
            Some(format!("~/{}", quote_shell(tail)))
        };
    }
    let is_windows_abs = dir.len() >= 3
        && dir.as_bytes()[0].is_ascii_alphabetic()
        && dir.as_bytes()[1] == b':'
        && matches!(dir.as_bytes()[2], b'\\' | b'/');
    if dir.starts_with('/') || is_windows_abs {
        return Some(quote_shell(dir));
    }
    None
}

/// Single-quote `text` for a POSIX shell, closing and reopening around
/// embedded quotes (`'` → `'\''`). Enough for the directory names
/// interpolated here, and the same quoting a user would expect from a shell.
pub fn quote_shell(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::{quote_shell, with_cwd};

    /// A captured command starts where the user's terminal is, not in the
    /// login shell's default directory — and paths with quotes/spaces must
    /// survive the interpolation.
    #[test]
    fn with_cwd_prefixes_quoted_directory() {
        assert_eq!(with_cwd("ls", None), "ls");
        assert_eq!(with_cwd("ls", Some("")), "ls");
        assert_eq!(with_cwd("ls", Some("/var/log")), "cd '/var/log' && ls");
        assert_eq!(
            with_cwd("cat file", Some("/tmp/it's here")),
            "cd '/tmp/it'\\''s here' && cat file"
        );
    }

    /// Prompts frequently report `~` or `~/...`; quoting the tilde suppresses
    /// POSIX tilde expansion and makes every `terminal_exec` call fail with
    /// `cd: ~: No such file or directory`.
    #[test]
    fn with_cwd_preserves_tilde_expansion() {
        assert_eq!(with_cwd("pwd", Some("~")), "cd ~ && pwd");
        assert_eq!(with_cwd("pwd", Some("~/")), "cd ~ && pwd");
        assert_eq!(with_cwd("pwd", Some("~///")), "cd ~ && pwd");
        assert_eq!(with_cwd("ls", Some("~/projects")), "cd ~/'projects' && ls");
        assert_eq!(
            with_cwd("cat file", Some("~/my dir/it's here")),
            "cd ~/'my dir/it'\\''s here' && cat file"
        );
        assert_eq!(
            with_cwd("ls", Some("~/$HOME")),
            "cd ~/'$HOME' && ls"
        );
    }

    /// Prompt parsers on RHEL/CentOS/Oh-My-Zsh may only see a relative folder
    /// basename like `crabport` or `.`; an out-of-band shell starts in `$HOME`
    /// so emitting `cd 'crabport'` would fail or land in the wrong directory.
    #[test]
    fn with_cwd_skips_unanchored_relative_paths() {
        assert_eq!(with_cwd("ls", Some(".")), "ls");
        assert_eq!(with_cwd("ls", Some("..")), "ls");
        assert_eq!(with_cwd("ls", Some("./sub")), "ls");
        assert_eq!(with_cwd("ls", Some("crabport")), "ls");
    }

    #[test]
    fn quote_shell_escapes_single_quotes() {
        assert_eq!(quote_shell("plain"), "'plain'");
        assert_eq!(quote_shell("a'b"), "'a'\\''b'");
    }

    /// End-to-end check against `/bin/sh`: running `with_cwd("pwd", Some("~"))`
    /// and a `~/...` subdirectory must succeed with empty stderr and land in
    /// `$HOME` (or its subdirectory).
    #[cfg(unix)]
    #[test]
    fn with_cwd_tilde_executes_cleanly_in_posix_shell() {
        let fake_home = std::env::temp_dir().join(format!(
            "crabport-tilde-test-{}",
            std::process::id()
        ));
        let sub = fake_home.join("my dir").join("it's here");
        std::fs::create_dir_all(&sub).expect("create fake home subdir");

        let run = |cwd: &str| {
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(with_cwd("pwd -P", Some(cwd)))
                .env("HOME", &fake_home)
                .current_dir("/")
                .output()
                .expect("run /bin/sh")
        };

        let out_home = run("~");
        let canonical_home = std::fs::canonicalize(&fake_home).unwrap();
        assert!(
            out_home.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_home.stderr)
        );
        assert!(out_home.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&out_home.stdout).trim(),
            canonical_home.to_string_lossy()
        );

        let out_sub = run("~/my dir/it's here");
        let canonical_sub = std::fs::canonicalize(&sub).unwrap();
        assert!(
            out_sub.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out_sub.stderr)
        );
        assert!(out_sub.stderr.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&out_sub.stdout).trim(),
            canonical_sub.to_string_lossy()
        );

        let _ = std::fs::remove_dir_all(&fake_home);
    }
}
