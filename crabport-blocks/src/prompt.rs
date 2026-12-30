//! Prompt detection, echoed-command stripping, and working directory
//! extraction across local and remote SSH shells (PowerShell, cmd.exe, bash,
//! zsh, fish, Starship, Oh-My-Zsh, CentOS/RHEL `[user@host dir]#`, Debian/Ubuntu
//! `user@host:dir$`, etc.).

/// Detect whether the first captured row is the shell's echo of `command`
/// (with or without a leading prompt).
pub fn line_matches_echoed_command(line: &str, command: &str) -> bool {
    let trimmed = line.trim();
    let cmd = command.lines().next().unwrap_or(command).trim();
    if trimmed.is_empty() || cmd.is_empty() {
        return false;
    }
    if trimmed == cmd {
        return true;
    }
    // Check if the row ends with the command after a prompt marker (`PS ...> cmd`,
    // `user@host:~$ cmd`, `~ % cmd`, `❯ cmd`, etc.).
    if let Some(prefix) = trimmed.strip_suffix(cmd) {
        let p = prefix.trim_end();
        return p.is_empty() || row_looks_like_prompt(p);
    }
    false
}

/// Heuristic check for whether a terminal row looks like an idle shell prompt
/// (PowerShell, cmd.exe, bash, zsh, fish, Starship, Oh-My-Zsh, SSH).
pub fn row_looks_like_prompt(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }
    // Windows PowerShell: `PS C:\Users\foo>` or `PS /home/foo>` (including
    // PSReadLine trailing predictive ghost text after `> `).
    if let Some(rest) = t.strip_prefix("PS ") {
        if rest.ends_with('>') {
            return true;
        }
        if let Some(gt) = rest.find('>') {
            let path_part = rest[..gt].trim();
            if !path_part.is_empty()
                && (path_part.contains('\\')
                    || path_part.contains('/')
                    || path_part.contains(':'))
            {
                return true;
            }
        }
    }
    // Windows cmd.exe: `C:\Users\foo>`
    if t.len() >= 3
        && t.as_bytes()[0].is_ascii_alphabetic()
        && t.as_bytes()[1] == b':'
        && t.ends_with('>')
    {
        return true;
    }
    // Bare or Starship / Oh-My-Zsh prompt glyphs
    if t.ends_with('❯') || t.ends_with('➜') || t.ends_with('λ') {
        return true;
    }
    // POSIX `user@host:path$` / `[user@host path]#` / `~/path %` / `root@host:/#`
    if let Some(last) = t.chars().last()
        && matches!(last, '$' | '%' | '#')
    {
        let prefix = &t[..t.len() - last.len_utf8()];
        if prefix.trim().is_empty()
            || prefix.contains('@')
            || prefix.contains(':')
            || prefix.contains('/')
            || prefix.contains('~')
        {
            return true;
        }
    }
    false
}

/// Extract an unexecuted command typed after a shell prompt on `line`.
///
/// Used when transitioning from classic Terminal mode into Blocks mode so
/// anything the user already typed at the prompt (without pressing Enter yet)
/// is carried seamlessly into the Blocks composer instead of being stranded in
/// the raw PTY line buffer.
///
/// Returns `None` if `line` does not begin with a recognizable shell prompt,
/// looks like a password/passphrase prompt, or has no command text after the
/// prompt marker.
pub fn extract_command_after_prompt(line: &str) -> Option<String> {
    let trimmed_end = line.trim_end();
    if trimmed_end.is_empty() {
        return None;
    }

    // Never sync password / passphrase / confirmation prompts into the composer.
    let lower = trimmed_end.to_ascii_lowercase();
    if lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("[sudo]")
        || lower.contains("verification code")
    {
        return None;
    }

    let trimmed = trimmed_end.trim_start();

    // 1. Windows PowerShell: `PS C:\Users\dev> git status`
    if let Some(rest) = trimmed.strip_prefix("PS ")
        && let Some(gt) = rest.find('>')
    {
        let path_part = rest[..gt].trim();
        if !path_part.is_empty()
            && (path_part.contains('\\') || path_part.contains('/') || path_part.contains(':'))
        {
            let cmd = rest[gt + 1..].trim();
            return (!cmd.is_empty()).then(|| cmd.to_string());
        }
    }

    // 2. Windows cmd.exe: `C:\Users\dev> dir`
    if trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && let Some(gt) = trimmed.find('>')
    {
        let cmd = trimmed[gt + 1..].trim();
        return (!cmd.is_empty()).then(|| cmd.to_string());
    }

    // 3. Unicode prompt sigils (Starship / Oh-My-Zsh / Fish): `~/repo ❯ cmd`
    for glyph in ['❯', '➜', 'λ'] {
        if let Some(pos) = trimmed.find(glyph) {
            let after = &trimmed[pos + glyph.len_utf8()..];
            // Require whitespace after the glyph (or check right after glyph).
            if after.starts_with(char::is_whitespace) {
                let cmd = after.trim();
                if !cmd.is_empty() {
                    return Some(cmd.to_string());
                }
            }
        }
    }

    // 4. POSIX prompts (`user@host:~/dir$ cmd`, `[root@box /etc]# cmd`,
    //    `weed@Mac Crabport % cmd`, `~/dir % cmd`, `$ cmd`):
    //    Find the first prompt sigil (`$`, `#`, `%`) followed by whitespace
    //    whose left side (including the sigil) satisfies `row_looks_like_prompt`.
    for (idx, ch) in trimmed.char_indices() {
        if !matches!(ch, '$' | '#' | '%') {
            continue;
        }
        let after_idx = idx + ch.len_utf8();
        let after = &trimmed[after_idx..];
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let prefix = &trimmed[..after_idx];
        if row_looks_like_prompt(prefix) {
            let cmd = after.trim();
            return (!cmd.is_empty()).then(|| cmd.to_string());
        }
    }

    None
}

/// Extract a working directory path from common local and SSH shell prompts
/// when OSC 7 isn't configured or hasn't been emitted yet.
///
/// Supported prompt shapes:
/// - PowerShell: `PS C:\Users\name\repo>`, `PS /home/user>`
/// - cmd.exe: `C:\Users\name>`
/// - Debian/Ubuntu/macOS bash/zsh: `user@host:~/app$`, `root@web:/var/log#`,
///   `(venv) ubuntu@prod:/etc/nginx$`
/// - RHEL/CentOS/Rocky/Fedora: `[root@server /var/log]#`, `[user@host ~]$`,
///   `[user@host crabport]$`
/// - Space-separated zsh/fish/macOS: `user@host ~/projects %`, `~/projects ❯`,
///   `➜  crabport git:(main)`
pub fn extract_cwd_from_prompt(line: &str) -> Option<String> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }

    // 1. PowerShell: `PS C:\foo>` or `PS /foo/bar>` (even with trailing text)
    if let Some(rest) = t.strip_prefix("PS ")
        && let Some(gt) = rest.find('>')
    {
        let p = rest[..gt].trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }

    // 2. cmd.exe: `C:\foo>`
    if t.len() >= 3
        && t.as_bytes()[0].is_ascii_alphabetic()
        && t.as_bytes()[1] == b':'
        && let Some(rest) = t.strip_suffix('>')
    {
        let p = rest.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }

    // Strip a trailing prompt sigil (`$`, `#`, `%`, `❯`, `➜`, `λ`, `>`).
    let sigil = t.chars().last()?;
    if !matches!(sigil, '$' | '#' | '%' | '❯' | '➜' | 'λ' | '>') {
        return None;
    }
    let body = t[..t.len() - sigil.len_utf8()].trim();
    if body.is_empty() {
        return None;
    }

    // Strip leading virtual-env / conda / nix tags such as `(venv) ` or `(base) `.
    let body = strip_leading_env_tags(body);

    // 3. Bracketed RHEL/CentOS/Alpine prompts: `[user@host /var/log]` or `[root@box ~]`
    if let Some(inner) = body.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let inner = inner.trim();
        if let Some((_, dir_part)) = inner.split_once(char::is_whitespace) {
            let dir = strip_trailing_git_branch(dir_part.trim());
            if looks_like_cwd_token(dir, true) {
                return Some(dir.to_string());
            }
        }
    }

    // 4. Classic SSH `user@host:/path/to/dir` or `user@host:~/dir` (also handles
    //    optional trailing git branch like `user@host:~/repo (main)`).
    if let Some(at_pos) = body.find('@') {
        let after_at = &body[at_pos + 1..];
        if let Some(colon_pos) = after_at.find(':') {
            let raw_dir = after_at[colon_pos + 1..].trim();
            let dir = strip_trailing_git_branch(raw_dir);
            if looks_like_cwd_token(dir, false) {
                return Some(dir.to_string());
            }
        }
        // Space-separated `user@host ~/dir` or `user@host /etc/nginx`
        if let Some((_, rest)) = after_at.split_once(char::is_whitespace) {
            let dir = strip_trailing_git_branch(rest.trim());
            if looks_like_cwd_token(dir, false) {
                return Some(dir.to_string());
            }
        }
    }

    // 5. Generic path-ending prompt: `~/projects`, `/var/www/html`,
    //    `~/repo (main)`, `host:/srv/app`, `➜  /opt/app`
    let cleaned = strip_trailing_git_branch(body);
    // Take the rightmost whitespace-delimited token that looks like a path.
    if let Some(token) = cleaned.split_whitespace().next_back() {
        let token = token.trim_matches(|c| c == '[' || c == ']' || c == '(' || c == ')');
        if let Some((_, after_colon)) = token.split_once(':')
            && looks_like_cwd_token(after_colon, false)
        {
            return Some(after_colon.to_string());
        }
        if looks_like_cwd_token(token, false) {
            return Some(token.to_string());
        }
    }

    None
}

fn strip_leading_env_tags(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed.strip_prefix('(')
            && let Some(close) = rest.find(')')
        {
            let after = rest[close + 1..].trim_start();
            if !after.is_empty() {
                s = after;
                continue;
            }
        }
        return trimmed;
    }
}

/// Remove trailing VCS suffixes commonly placed right after the path in SSH
/// prompts (e.g. `~/repo (main)`, `~/repo git:(main)`, `~/repo on  main`).
fn strip_trailing_git_branch(s: &str) -> &str {
    let mut cur = s.trim();
    if let Some((left, _)) = cur.split_once(" on ") {
        cur = left.trim();
    }
    if let Some((left, _)) = cur.split_once(" git:(") {
        cur = left.trim();
    }
    if let Some(paren) = cur.rfind(" (")
        && cur.ends_with(')')
    {
        cur = cur[..paren].trim();
    }
    cur
}

/// Return true if `token` looks like a shell working directory.
/// When `allow_basename` is true (e.g. inside `[user@host dir]#`), single
/// directory names like `crabport` or `~` are accepted too.
fn looks_like_cwd_token(token: &str, allow_basename: bool) -> bool {
    let t = token.trim();
    if t.is_empty() || t.len() > 260 {
        return false;
    }
    if t == "~" || t == "/" || t == "." || t == ".." {
        return true;
    }
    if t.starts_with("~/") || t.starts_with('/') || t.starts_with("./") || t.starts_with("../") {
        return true;
    }
    if t.len() >= 3 && t.as_bytes()[0].is_ascii_alphabetic() && t.as_bytes()[1] == b':' {
        return true;
    }
    if allow_basename {
        return t
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_looks_like_prompt_detects_common_shells() {
        assert!(row_looks_like_prompt("PS C:\\Users\\dev\\repo>"));
        assert!(row_looks_like_prompt(
            "PS C:\\Users\\dev\\repo> git status"
        ));
        assert!(row_looks_like_prompt("C:\\Windows\\System32>"));
        assert!(row_looks_like_prompt("root@prod-01:/var/log#"));
        assert!(row_looks_like_prompt("ubuntu@host:~/app$"));
        assert!(row_looks_like_prompt("[root@centos /etc/nginx]#"));
        assert!(row_looks_like_prompt("~/projects ❯"));
        assert!(!row_looks_like_prompt("hello world"));
        assert!(!row_looks_like_prompt(""));
    }

    #[test]
    fn line_matches_echoed_command_handles_bare_and_prompted_lines() {
        assert!(line_matches_echoed_command("ls -la", "ls -la"));
        assert!(line_matches_echoed_command(
            "PS C:\\Users\\dev> git status",
            "git status"
        ));
        assert!(line_matches_echoed_command(
            "root@host:~# uname -a",
            "uname -a"
        ));
        assert!(!line_matches_echoed_command("total 48", "ls -la"));
    }

    #[test]
    fn extract_cwd_parses_windows_and_ssh_prompts() {
        assert_eq!(
            extract_cwd_from_prompt("PS C:\\Users\\98419\\Downloads\\CrabPort> "),
            Some("C:\\Users\\98419\\Downloads\\CrabPort".to_string())
        );
        assert_eq!(
            extract_cwd_from_prompt("D:\\workspace>"),
            Some("D:\\workspace".to_string())
        );
        // Debian / Ubuntu SSH bash
        assert_eq!(
            extract_cwd_from_prompt("ubuntu@prod-01:~/services/api$ "),
            Some("~/services/api".to_string())
        );
        assert_eq!(
            extract_cwd_from_prompt("root@db-1:/var/lib/postgresql#"),
            Some("/var/lib/postgresql".to_string())
        );
        // Virtualenv + git branch
        assert_eq!(
            extract_cwd_from_prompt("(venv) dev@box:~/app (main)$"),
            Some("~/app".to_string())
        );
        // CentOS / RHEL bracketed prompt
        assert_eq!(
            extract_cwd_from_prompt("[root@centos7 /etc/nginx]# "),
            Some("/etc/nginx".to_string())
        );
        assert_eq!(
            extract_cwd_from_prompt("[deploy@web01 ~]$"),
            Some("~".to_string())
        );
        assert_eq!(
            extract_cwd_from_prompt("[deploy@web01 crabport]$"),
            Some("crabport".to_string())
        );
        // Zsh / Starship
        assert_eq!(
            extract_cwd_from_prompt("dev@macbook ~/Projects/CrabPort % "),
            Some("~/Projects/CrabPort".to_string())
        );
        assert_eq!(
            extract_cwd_from_prompt("~/Projects/CrabPort on  dev ❯"),
            Some("~/Projects/CrabPort".to_string())
        );
        assert_eq!(extract_cwd_from_prompt("echo hello"), None);
    }

    #[test]
    fn extract_command_after_prompt_handles_common_shells() {
        assert_eq!(
            extract_command_after_prompt("weed@Mac Crabport % git status --short"),
            Some("git status --short".to_string())
        );
        assert_eq!(
            extract_command_after_prompt("ubuntu@prod:~/app$ ls -la | grep foo"),
            Some("ls -la | grep foo".to_string())
        );
        assert_eq!(
            extract_command_after_prompt("[root@box /etc/nginx]# cat nginx.conf"),
            Some("cat nginx.conf".to_string())
        );
        assert_eq!(
            extract_command_after_prompt("PS C:\\Users\\dev\\repo> cargo test"),
            Some("cargo test".to_string())
        );
        assert_eq!(
            extract_command_after_prompt("C:\\Windows\\System32> ipconfig /all"),
            Some("ipconfig /all".to_string())
        );
        assert_eq!(
            extract_command_after_prompt("~/projects ❯ echo $HOME"),
            Some("echo $HOME".to_string())
        );
        assert_eq!(extract_command_after_prompt("weed@Mac Crabport % "), None);
        assert_eq!(extract_command_after_prompt("plain output line"), None);
        assert_eq!(
            extract_command_after_prompt("[sudo] password for weed: secret"),
            None
        );
    }
}
