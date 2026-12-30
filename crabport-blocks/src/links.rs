//! Clickable link detection for Blocks mode command output.
//!
//! Scans the rendered output text (plus any OSC 8 hyperlink spans captured from
//! `alacritty_terminal`) to produce sorted, non-overlapping [`OutputLink`]
//! ranges:
//! - `http://` / `https://` URLs
//! - `file://` URIs (local terminals)
//! - Existing local filesystem paths (absolute, `~/...`, `./...`, `../...`,
//!   relative paths with optional `:line[:col]` or `(line,col)` suffixes, quoted
//!   or whole-line paths containing spaces, and bare filenames/directories inside
//!   the block's working directory).
//!
//! Filesystem checks are strictly bounded: bare names in `base_cwd` are checked
//! against a single `read_dir` snapshot, and `metadata` lookups are memoized
//! and capped so even 300-line blocks stay sub-millisecond.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// Maximum distinct `std::fs::metadata` probes per block scan.
const MAX_STAT_PROBES: usize = 256;
/// Maximum `read_dir` entries indexed from `base_cwd` for bare filename matching.
const MAX_CWD_ENTRIES: usize = 1024;

/// Target opened when the user Cmd/Ctrl+clicks a detected link in block output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputLinkTarget {
    /// Existing local file or directory path.
    LocalPath { path: PathBuf, is_dir: bool },
    /// External HTTP(S) URL.
    Url(String),
}

/// One clickable link range inside the rendered block output string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputLink {
    /// Exact UTF-8 byte range inside the rendered output text.
    pub range: Range<usize>,
    pub target: OutputLinkTarget,
}

/// Contextual inputs controlling which links are resolved.
pub struct LinkDetectContext<'a> {
    /// Whether this terminal pane is running a local shell (enables local
    /// filesystem path & `file://` link resolution).
    pub is_local: bool,
    /// Working directory for resolving relative paths (typically `block.cwd`,
    /// falling back to the pane's current CWD).
    pub base_cwd: Option<&'a str>,
    /// Local user home directory for expanding `~/...`.
    pub local_home: Option<&'a Path>,
}

/// Expand `~` / `~/...` against `local_home` and lexically clean `.` / `..`.
pub fn expand_local_path_str(raw: &str, local_home: Option<&Path>) -> Option<PathBuf> {
    let p = if raw == "~" {
        local_home?.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let home = local_home?;
        if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        }
    } else {
        PathBuf::from(raw)
    };
    Some(normalize_lexical_path(&p))
}

/// Find the link covering UTF-8 byte `offset` in a sorted, non-overlapping
/// `links` slice.
pub fn link_at_offset(links: &[OutputLink], offset: usize) -> Option<&OutputLink> {
    let idx = links.partition_point(|l| l.range.start <= offset);
    if idx == 0 {
        return None;
    }
    let cand = &links[idx - 1];
    if offset >= cand.range.start && offset < cand.range.end {
        Some(cand)
    } else {
        None
    }
}

/// Detect clickable links in `text` (which may contain `\u{00A0}` non-breaking
/// indentation spaces from `preserve_indent_spaces`), combining explicit
/// `osc8_links` with plain-text URL and local path detection.
pub fn detect_output_links(
    text: &str,
    osc8_links: &[(Range<usize>, String)],
    ctx: &LinkDetectContext<'_>,
) -> Vec<OutputLink> {
    if text.is_empty() {
        return Vec::new();
    }

    let mut detector = LinkDetector::new(ctx);
    let mut out: Vec<OutputLink> = Vec::new();

    // 1. Explicit OSC 8 terminal hyperlinks first.
    for (range, uri) in osc8_links {
        if range.start >= range.end || range.end > text.len() {
            continue;
        }
        if !text.is_char_boundary(range.start) || !text.is_char_boundary(range.end) {
            continue;
        }
        if let Some(target) = detector.resolve_uri(uri) {
            out.push(OutputLink {
                range: range.clone(),
                target,
            });
        }
    }

    // 2. Plain-text line-by-line scan.
    let mut line_start = 0usize;
    for raw_line in text.split('\n') {
        let line_end = line_start + raw_line.len();
        detector.scan_line(raw_line, line_start, &mut out);
        line_start = line_end + 1;
    }

    // Guarantee strictly sorted, non-overlapping ranges within `0..text.len()`.
    out.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then_with(|| b.range.len().cmp(&a.range.len()))
    });

    let mut deduped: Vec<OutputLink> = Vec::with_capacity(out.len());
    let mut cursor = 0usize;
    for link in out {
        if link.range.start < cursor || link.range.start >= link.range.end {
            continue;
        }
        cursor = link.range.end;
        deduped.push(link);
    }
    deduped
}

struct LinkDetector<'a> {
    is_local: bool,
    local_home: Option<&'a Path>,
    base_dir: Option<PathBuf>,
    cwd_entries_loaded: bool,
    cwd_entries: HashMap<String, bool>,
    stat_cache: HashMap<PathBuf, Option<bool>>,
    stat_probes: usize,
}

impl<'a> LinkDetector<'a> {
    fn new(ctx: &LinkDetectContext<'a>) -> Self {
        let base_dir = if ctx.is_local {
            ctx.base_cwd
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|raw| expand_local_path_str(raw, ctx.local_home))
                .filter(|p| p.is_absolute())
        } else {
            None
        };
        Self {
            is_local: ctx.is_local,
            local_home: ctx.local_home,
            base_dir,
            cwd_entries_loaded: false,
            cwd_entries: HashMap::new(),
            stat_cache: HashMap::new(),
            stat_probes: 0,
        }
    }

    fn ensure_cwd_entries(&mut self) {
        if self.cwd_entries_loaded {
            return;
        }
        self.cwd_entries_loaded = true;
        let Some(dir) = &self.base_dir else {
            return;
        };
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten().take(MAX_CWD_ENTRIES) {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = match entry.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => std::fs::metadata(entry.path())
                    .map(|m| m.is_dir())
                    .unwrap_or(false),
                _ => false,
            };
            self.cwd_entries.insert(name, is_dir);
        }
    }

    /// Check whether `path` exists locally and whether it is a directory,
    /// using per-block memoization and a strict probe budget.
    fn stat_local(&mut self, path: &Path) -> Option<bool> {
        if !self.is_local {
            return None;
        }
        if let Some(&cached) = self.stat_cache.get(path) {
            return cached;
        }
        if self.stat_probes >= MAX_STAT_PROBES {
            return None;
        }
        self.stat_probes += 1;
        let res = std::fs::metadata(path).ok().map(|m| m.is_dir());
        self.stat_cache.insert(path.to_path_buf(), res);
        res
    }

    fn resolve_uri(&mut self, uri: &str) -> Option<OutputLinkTarget> {
        let trimmed = uri.trim();
        if is_http_url(trimmed) {
            return Some(OutputLinkTarget::Url(trimmed.to_string()));
        }
        if self.is_local && trimmed.starts_with("file://") {
            let path = parse_file_uri(trimmed)?;
            let is_dir = self.stat_local(&path)?;
            return Some(OutputLinkTarget::LocalPath { path, is_dir });
        }
        None
    }

    fn scan_line(&mut self, line: &str, line_start: usize, out: &mut Vec<OutputLink>) {
        if line.is_empty() {
            return;
        }

        // Fast path: whole-line local path containing spaces (e.g. `pwd` or
        // `find` output under `/Users/name/My Projects/foo`).
        if self.is_local {
            if let Some((trim_s, trim_e)) = trim_ws_bounds(line) {
                let trimmed = &line[trim_s..trim_e];
                if contains_ws_or_nbsp(trimmed) && looks_like_abs_or_home_path(trimmed) {
                    let abs_range = (line_start + trim_s)..(line_start + trim_e);
                    if !overlaps_any(out, &abs_range) {
                        let normalized = trimmed.replace('\u{00A0}', " ");
                        if let Some((path, is_dir)) = self.try_resolve_local_candidate(&normalized)
                        {
                            out.push(OutputLink {
                                range: abs_range,
                                target: OutputLinkTarget::LocalPath { path, is_dir },
                            });
                            return;
                        }
                    }
                }
            }

            // Quoted paths containing spaces (e.g. `"/Users/me/My Folder/a.txt"`).
            self.scan_quoted_paths(line, line_start, out);
        }

        // Whitespace/NBSP-delimited tokens.
        let mut idx = 0usize;
        while idx < line.len() {
            // Skip whitespace / NBSP / CR
            let rest = &line[idx..];
            let Some((rel_non_ws, _)) = rest.char_indices().find(|&(_, c)| !is_sep_char(c)) else {
                break;
            };
            let tok_start = idx + rel_non_ws;
            let tok_rest = &line[tok_start..];
            let tok_len = tok_rest
                .char_indices()
                .find(|&(_, c)| is_sep_char(c))
                .map_or(tok_rest.len(), |(p, _)| p);
            let tok_end = tok_start + tok_len;
            idx = tok_end;

            let abs_tok_range = (line_start + tok_start)..(line_start + tok_end);
            if overlaps_any(out, &abs_tok_range) {
                continue;
            }

            if let Some(link) = self.classify_token(&line[tok_start..tok_end], line_start + tok_start)
            {
                if !overlaps_any(out, &link.range) {
                    out.push(link);
                }
            }
        }
    }

    fn scan_quoted_paths(&mut self, line: &str, line_start: usize, out: &mut Vec<OutputLink>) {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                let quote = b;
                let inner_start = i + 1;
                if let Some(rel_close) = bytes[inner_start..].iter().position(|&c| c == quote) {
                    let inner_end = inner_start + rel_close;
                    let inner = &line[inner_start..inner_end];
                    if contains_ws_or_nbsp(inner)
                        && (inner.contains('/') || inner.contains('\\'))
                    {
                        let abs_range = (line_start + inner_start)..(line_start + inner_end);
                        if !overlaps_any(out, &abs_range) {
                            let normalized = inner.replace('\u{00A0}', " ");
                            if let Some((path, is_dir)) =
                                self.try_resolve_local_candidate(&normalized)
                            {
                                out.push(OutputLink {
                                    range: abs_range,
                                    target: OutputLinkTarget::LocalPath { path, is_dir },
                                });
                            }
                        }
                    }
                    i = inner_end + 1;
                    continue;
                }
            }
            i += 1;
        }
    }

    fn classify_token(&mut self, raw: &str, abs_start: usize) -> Option<OutputLink> {
        // 1. Strip leading wrapper characters (`(`, `[`, `{`, `<`, `"`, `'`, `` ` ``).
        let mut start = 0usize;
        let mut end = raw.len();
        while start < end {
            let ch = raw[start..end].chars().next()?;
            if matches!(ch, '(' | '[' | '{' | '<' | '"' | '\'' | '`') {
                start += ch.len_utf8();
            } else {
                break;
            }
        }
        if start >= end {
            return None;
        }

        // 2. Strip `key=` / `--flag=` prefix when the token is not already a URL or path.
        let slice = &raw[start..end];
        if !is_http_url(slice)
            && !slice.starts_with("file://")
            && !looks_like_abs_or_home_path(slice)
            && !slice.starts_with("./")
            && !slice.starts_with("../")
            && !slice.starts_with(".\\")
            && !slice.starts_with("..\\")
        {
            if let Some(eq_pos) = slice.find('=') {
                let after = &slice[eq_pos + 1..];
                if !after.is_empty() {
                    start += eq_pos + 1;
                    while start < end {
                        let ch = raw[start..end].chars().next()?;
                        if matches!(ch, '"' | '\'' | '`' | '(' | '[' | '<') {
                            start += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        if start >= end {
            return None;
        }

        // 3. HTTP(S) URLs (works for both local and remote terminals).
        let slice = &raw[start..end];
        if is_http_url(slice) {
            let trimmed_len = trim_url_end(slice);
            let url = &slice[..trimmed_len];
            if has_url_host(url) {
                return Some(OutputLink {
                    range: (abs_start + start)..(abs_start + start + trimmed_len),
                    target: OutputLinkTarget::Url(url.to_string()),
                });
            }
            return None;
        }

        if !self.is_local {
            return None;
        }

        // 4. `file://` URLs (local terminal).
        if slice.starts_with("file://") {
            let trimmed_len = trim_url_end(slice);
            let uri = &slice[..trimmed_len];
            if let Some(path) = parse_file_uri(uri) {
                if let Some(is_dir) = self.stat_local(&path) {
                    return Some(OutputLink {
                        range: (abs_start + start)..(abs_start + start + trimmed_len),
                        target: OutputLinkTarget::LocalPath { path, is_dir },
                    });
                }
            }
            return None;
        }

        // 5. Trim trailing wrapper punctuation for filesystem paths.
        end = start + trim_path_wrappers_end(&raw[start..end]);
        if start >= end {
            return None;
        }

        let cand = &raw[start..end];

        // 5a. Direct candidate match (e.g. `/Users/a/b`, `./src/main.rs`, `Cargo.toml`).
        if let Some((path, is_dir)) = self.try_resolve_local_candidate(cand) {
            return Some(OutputLink {
                range: (abs_start + start)..(abs_start + end),
                target: OutputLinkTarget::LocalPath { path, is_dir },
            });
        }

        // 5b. Strip trailing sentence punctuation (`:`, `.`) and retry.
        let stripped = cand.trim_end_matches([':', '.']);
        if stripped.len() < cand.len() && !stripped.is_empty() {
            if let Some((path, is_dir)) = self.try_resolve_local_candidate(stripped) {
                return Some(OutputLink {
                    range: (abs_start + start)..(abs_start + start + stripped.len()),
                    target: OutputLinkTarget::LocalPath { path, is_dir },
                });
            }
        }

        // 5c. `path:line[:col]` or `grep`/`rg` `path:line:code...`
        if let Some((display_len, path, is_dir)) = self.try_resolve_colon_location(cand) {
            return Some(OutputLink {
                range: (abs_start + start)..(abs_start + start + display_len),
                target: OutputLinkTarget::LocalPath { path, is_dir },
            });
        }

        // 5d. `path(line)` / `path(line,col)` (MSVC / TypeScript / compiler diagnostics)
        if let Some((display_len, path, is_dir)) = self.try_resolve_paren_location(cand) {
            return Some(OutputLink {
                range: (abs_start + start)..(abs_start + start + display_len),
                target: OutputLinkTarget::LocalPath { path, is_dir },
            });
        }

        None
    }

    fn try_resolve_colon_location(&mut self, cand: &str) -> Option<(usize, PathBuf, bool)> {
        // Avoid treating Windows drive colon (`C:\...`) as a `:line` separator,
        // and never slice `cand` at a raw byte index inside a multi-byte UTF-8
        // character (e.g. CJK tokens like `网络: 已连接`).
        let first_char_len = cand.chars().next().map_or(0, char::len_utf8);
        let min_colon_idx = if starts_with_windows_drive(cand) {
            2
        } else {
            first_char_len
        };
        let bytes = cand.as_bytes();

        // Walk colons from left to right looking for `<existing-path>:<digits>...`
        // (handles both `src/main.rs:42:10` and `rg`'s `src/main.rs:42:fn_name`).
        let mut search_from = min_colon_idx;
        while search_from < bytes.len() {
            let Some(rel) = bytes[search_from..].iter().position(|&b| b == b':') else {
                break;
            };
            let colon_idx = search_from + rel;
            let path_part = &cand[..colon_idx];
            let after_colon = &cand[colon_idx + 1..];

            let line_digits_len = after_colon
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();

            if line_digits_len > 0 && !path_part.is_empty() {
                if let Some((path, is_dir)) = self.try_resolve_local_candidate(path_part) {
                    let mut display_end = colon_idx + 1 + line_digits_len;
                    let after_line = &cand[display_end..];
                    if let Some(rest_col) = after_line.strip_prefix(':') {
                        let col_digits_len = rest_col
                            .bytes()
                            .take_while(|b| b.is_ascii_digit())
                            .count();
                        if col_digits_len > 0 {
                            display_end += 1 + col_digits_len;
                        }
                    }
                    return Some((display_end, path, is_dir));
                }
            }
            search_from = colon_idx + 1;
        }
        None
    }

    fn try_resolve_paren_location(&mut self, cand: &str) -> Option<(usize, PathBuf, bool)> {
        let open = cand.rfind('(')?;
        let close = cand[open + 1..].find(')')?;
        let inside = &cand[open + 1..open + 1 + close];
        if inside.is_empty()
            || !inside
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b',')
        {
            return None;
        }
        let path_part = &cand[..open];
        if path_part.is_empty() {
            return None;
        }
        let (path, is_dir) = self.try_resolve_local_candidate(path_part)?;
        Some((open + 1 + close + 1, path, is_dir))
    }

    /// Resolve a candidate path string against `local_home` / `base_dir` and
    /// confirm it exists on the local filesystem.
    fn try_resolve_local_candidate(&mut self, cand: &str) -> Option<(PathBuf, bool)> {
        if cand.is_empty()
            || cand == "."
            || cand == ".."
            || cand == "/"
            || cand == "\\"
            || cand.starts_with("//")
            || cand.contains("://")
        {
            return None;
        }

        // Home-relative path (`~/...` or `~\...`)
        if cand.starts_with("~/") || cand.starts_with("~\\") {
            let path = expand_local_path_str(cand, self.local_home)?;
            let is_dir = self.stat_local(&path)?;
            return Some((path, is_dir));
        }

        // Absolute path (`/foo/...` or Windows `C:\...` / `C:/...`)
        if cand.starts_with('/') || starts_with_windows_drive(cand) {
            let path = normalize_lexical_path(Path::new(cand));
            let is_dir = self.stat_local(&path)?;
            return Some((path, is_dir));
        }

        // Relative path containing `/` or `\` (e.g. `./src/main.rs`, `../README.md`, `src/lib.rs`)
        if cand.contains('/') || cand.contains('\\') {
            // Skip tokens that look like CLI flags (`--foo/bar`) or ratios (`1/2`).
            if cand.starts_with('-')
                || cand
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'/' || b == b'.')
            {
                return None;
            }
            let base = self.base_dir.as_ref()?;
            let joined = normalize_lexical_path(&base.join(cand));
            let is_dir = self.stat_local(&joined)?;
            return Some((joined, is_dir));
        }

        // Bare filename or directory name in `base_dir` (e.g. `Cargo.toml`, `crabport-ui` in `ls`).
        if cand.starts_with('-')
            || cand.bytes().all(|b| b.is_ascii_digit())
            || (cand.len() == 1 && !cand.as_bytes()[0].is_ascii_alphanumeric())
        {
            return None;
        }
        self.base_dir.as_ref()?;
        self.ensure_cwd_entries();
        let &is_dir = self.cwd_entries.get(cand)?;
        let path = normalize_lexical_path(&self.base_dir.as_ref()?.join(cand));
        Some((path, is_dir))
    }
}

fn is_sep_char(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\u{00A0}')
}

fn contains_ws_or_nbsp(s: &str) -> bool {
    s.chars().any(is_sep_char)
}

fn trim_ws_bounds(s: &str) -> Option<(usize, usize)> {
    let start = s.char_indices().find(|&(_, c)| !is_sep_char(c))?.0;
    let end = s
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_sep_char(c))
        .map(|(i, c)| i + c.len_utf8())?;
    (start < end).then_some((start, end))
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("https://") || s.starts_with("http://")
}

fn has_url_host(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or("");
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.starts_with('.')
}

fn starts_with_windows_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn looks_like_abs_or_home_path(s: &str) -> bool {
    (s.starts_with('/') && !s.starts_with("//"))
        || s.starts_with("~/")
        || s.starts_with("~\\")
        || starts_with_windows_drive(s)
}

fn overlaps_any(links: &[OutputLink], range: &Range<usize>) -> bool {
    links
        .iter()
        .any(|l| l.range.start < range.end && range.start < l.range.end)
}

/// Trim trailing punctuation from a URL while preserving balanced `()` / `[]` / `{}`.
fn trim_url_end(s: &str) -> usize {
    let mut end = s.len();
    while end > 0 {
        let Some(ch) = s[..end].chars().next_back() else {
            break;
        };
        let should_trim = match ch {
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '`' | '>' => true,
            ')' => unmatched_closer(&s[..end], '(', ')'),
            ']' => unmatched_closer(&s[..end], '[', ']'),
            '}' => unmatched_closer(&s[..end], '{', '}'),
            _ => false,
        };
        if should_trim {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Trim trailing wrapper/sentence delimiters from a path candidate while
/// keeping balanced `(...)` (e.g. `src/main.rs(12,5)`).
fn trim_path_wrappers_end(s: &str) -> usize {
    let mut end = s.len();
    while end > 0 {
        let Some(ch) = s[..end].chars().next_back() else {
            break;
        };
        let should_trim = match ch {
            ',' | ';' | '!' | '?' | '"' | '\'' | '`' | '>' => true,
            ')' => unmatched_closer(&s[..end], '(', ')'),
            ']' => unmatched_closer(&s[..end], '[', ']'),
            '}' => unmatched_closer(&s[..end], '{', '}'),
            _ => false,
        };
        if should_trim {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn unmatched_closer(s: &str, open: char, close: char) -> bool {
    let opens = s.chars().filter(|&c| c == open).count();
    let closes = s.chars().filter(|&c| c == close).count();
    closes > opens
}

/// Decode a `file://` URI (`file:///path`, `file://localhost/path`, or
/// `file://hostname/path` emitted by OSC 8 tools like `ls --hyperlink`) into a
/// local `PathBuf`.
pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if rest.starts_with('/') {
        rest
    } else {
        // Strip authority (`localhost` or local hostname) up to the first `/`.
        let slash = rest.find('/')?;
        &rest[slash..]
    };
    let decoded = percent_decode(raw_path);
    if decoded.is_empty() {
        return None;
    }
    // Windows `file:///C:/Users/...` → `C:/Users/...`
    let path_str = if cfg!(target_os = "windows")
        && decoded.starts_with('/')
        && starts_with_windows_drive(&decoded[1..])
    {
        &decoded[1..]
    } else {
        decoded.as_str()
    };
    Some(normalize_lexical_path(Path::new(path_str)))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "crabport-blocks-links-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("My Folder")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("My Folder").join("note.txt"), "hi\n").unwrap();
        root
    }

    #[test]
    fn detects_local_files_dirs_line_refs_and_urls() {
        let root = make_temp_tree("basic");
        let root_str = root.to_string_lossy().to_string();
        let abs_file = root.join("src").join("main.rs");
        let abs_str = abs_file.to_string_lossy().to_string();

        let text = format!(
            "Cargo.toml\u{00A0}\u{00A0}src\n--> src/main.rs:12:4\nsee {abs_str}.\nhttps://example.com/docs_(v1)."
        );
        let ctx = LinkDetectContext {
            is_local: true,
            base_cwd: Some(&root_str),
            local_home: None,
        };
        let links = detect_output_links(&text, &[], &ctx);

        // 1. Bare filename in cwd (`Cargo.toml`)
        let cargo_link = links
            .iter()
            .find(|l| &text[l.range.clone()] == "Cargo.toml")
            .expect("Cargo.toml link");
        assert_eq!(
            cargo_link.target,
            OutputLinkTarget::LocalPath {
                path: root.join("Cargo.toml"),
                is_dir: false,
            }
        );

        // 2. Bare directory in cwd (`src`)
        let src_link = links
            .iter()
            .find(|l| &text[l.range.clone()] == "src")
            .expect("src dir link");
        assert_eq!(
            src_link.target,
            OutputLinkTarget::LocalPath {
                path: root.join("src"),
                is_dir: true,
            }
        );

        // 3. Relative path with `:line:col` (`src/main.rs:12:4`)
        let line_ref = links
            .iter()
            .find(|l| &text[l.range.clone()] == "src/main.rs:12:4")
            .expect("src/main.rs:12:4 link");
        assert_eq!(
            line_ref.target,
            OutputLinkTarget::LocalPath {
                path: abs_file.clone(),
                is_dir: false,
            }
        );

        // 4. Absolute path with trailing sentence dot stripped
        let abs_link = links
            .iter()
            .find(|l| &text[l.range.clone()] == abs_str)
            .expect("abs path link");
        assert_eq!(
            abs_link.target,
            OutputLinkTarget::LocalPath {
                path: abs_file,
                is_dir: false,
            }
        );

        // 5. URL preserving balanced parentheses while trimming trailing `.`
        let url_link = links
            .iter()
            .find(|l| &text[l.range.clone()] == "https://example.com/docs_(v1)")
            .expect("url link");
        assert_eq!(
            url_link.target,
            OutputLinkTarget::Url("https://example.com/docs_(v1)".to_string())
        );

        // Binary-search offset lookup
        let mid = line_ref.range.start + 3;
        assert_eq!(link_at_offset(&links, mid), Some(line_ref));
        assert_eq!(link_at_offset(&links, line_ref.range.end), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn detects_whole_line_and_quoted_paths_with_spaces() {
        let root = make_temp_tree("spaces");
        let root_str = root.to_string_lossy().to_string();
        let space_dir = root.join("My Folder");
        let space_file = space_dir.join("note.txt");

        let text = format!(
            "{}\nopened \"{}\"",
            space_dir.to_string_lossy(),
            space_file.to_string_lossy()
        );
        let ctx = LinkDetectContext {
            is_local: true,
            base_cwd: Some(&root_str),
            local_home: None,
        };
        let links = detect_output_links(&text, &[], &ctx);

        assert!(links.iter().any(|l| {
            l.target
                == OutputLinkTarget::LocalPath {
                    path: space_dir.clone(),
                    is_dir: true,
                }
        }));
        assert!(links.iter().any(|l| {
            l.target
                == OutputLinkTarget::LocalPath {
                    path: space_file.clone(),
                    is_dir: false,
                }
        }));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn remote_terminal_skips_local_paths_but_keeps_http_urls() {
        let root = make_temp_tree("remote");
        let root_str = root.to_string_lossy().to_string();
        let text = format!("Cargo.toml {root_str} https://rust-lang.org");
        let ctx = LinkDetectContext {
            is_local: false,
            base_cwd: Some(&root_str),
            local_home: None,
        };
        let links = detect_output_links(&text, &[], &ctx);
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].target,
            OutputLinkTarget::Url("https://rust-lang.org".to_string())
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_osc8_file_uri_with_hostname_and_percent_encoding() {
        let root = make_temp_tree("osc8");
        let space_file = root.join("My Folder").join("note.txt");
        let encoded = space_file.to_string_lossy().replace(' ', "%20");
        let uri = if encoded.starts_with('/') {
            format!("file://Mac.local{encoded}")
        } else {
            format!("file:///{encoded}")
        };
        let text = "note.txt";
        let ctx = LinkDetectContext {
            is_local: true,
            base_cwd: None,
            local_home: None,
        };
        let links = detect_output_links(text, &[(0..text.len(), uri)], &ctx);
        assert_eq!(links.len(), 1);
        assert_eq!(
            links[0].target,
            OutputLinkTarget::LocalPath {
                path: space_file,
                is_dir: false,
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handles_cjk_tokens_with_colons_without_utf8_boundary_panic() {
        let root = make_temp_tree("cjk");
        let root_str = root.to_string_lossy().to_string();
        let text = "网络: 已连接\n错误:12:3\n提示：无路径\nsrc/main.rs:10";
        let ctx = LinkDetectContext {
            is_local: true,
            base_cwd: Some(&root_str),
            local_home: None,
        };
        let links = detect_output_links(text, &[], &ctx);
        assert_eq!(links.len(), 1);
        assert_eq!(&text[links[0].range.clone()], "src/main.rs:10");

        let _ = std::fs::remove_dir_all(&root);
    }
}
