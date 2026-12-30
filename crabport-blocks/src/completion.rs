//! Fast, declarative command completion engine for Blocks mode.
//!
//! Combines four ranking layers into a compact suggestion list + inline
//! ghost-text suffix:
//! 1. **Session & shell history**: previously run commands matching the typed
//!    prefix (exact prefix matches also power inline ghost text).
//! 2. **Declarative TOML specs + community `tldr-pages` catalog**
//!    ([`crate::spec::CompletionCatalog`]): command names, descriptions,
//!    nested subcommands, and per-command `complete_path` rules.
//! 3. **Smart path completion (local & remote SSH)**:
//!    - Local terminals resolve `/`, `C:\`, `~/`, `./`, `../`, and nested
//!      directories with a short TTL cache.
//!    - Remote SSH terminals check both SFTP's live listing and an async
//!      per-directory cache populated via out-of-band `ls -1Ap` queries (so
//!      typing `cd /` or `ls /etc/` dynamically lists directories on the remote
//!      host without touching the interactive shell or SFTP panel).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::available::AvailableCommands;
use crate::slash::SLASH_COMMANDS;
use crate::spec::{CompletionCatalog, PathCompletionMode, global_catalog};

const DEFAULT_VISIBLE_COMPLETIONS: usize = 8;
const MAX_PER_GROUP_IN_FIRST_PAGE: usize = 4;
const MAX_TOTAL_COMPLETIONS: usize = 512;
const LOCAL_DIR_CACHE_TTL: Duration = Duration::from_secs(2);
const REMOTE_DIR_CACHE_TTL: Duration = Duration::from_secs(15);

/// Category tag rendered beside each completion item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionKind {
    History,
    Snippet,
    Slash,
    Command,
    Subcommand,
    Directory,
    File,
}

/// One saved code snippet passed into [`CompletionContext`] so snippets can be
/// matched by either their display name or their command text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnippetHint {
    pub name: String,
    pub command: String,
    pub favorite: bool,
}

/// One remote directory entry supplied by SFTP or an async `ls -1Ap` probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteEntryHint {
    pub name: String,
    pub is_dir: bool,
}

/// Snapshot of contextual data passed into [`CompletionEngine::query`].
pub struct CompletionContext<'a> {
    /// Commands executed in the current Blocks session (oldest → newest).
    pub session_commands: &'a [String],
    /// Global/tab history entries (most recent first).
    pub history: &'a [String],
    /// Saved global code snippets (matched by both name and command text).
    pub snippets: &'a [SnippetHint],
    /// Current working directory (if known).
    pub cwd: Option<&'a str>,
    /// Local user home directory (for expanding `~/` in local terminals).
    pub local_home: Option<&'a Path>,
    /// True when the pane is connected to a remote SSH/Telnet host.
    pub is_remote: bool,
    /// Whether remote SSH path probing (`cd /`, `ls /etc/`) is enabled.
    pub remote_path_completion: bool,
    /// Optional cached SFTP directory path + entries for instant zero-RTT hits.
    pub remote_dir: Option<(&'a str, &'a [RemoteEntryHint])>,
    /// Executables & shell built-ins installed on the target host (local `PATH`
    /// or remote SSH `$PATH`). When `Some` and non-empty, catalog top-level
    /// commands not present on the host are filtered out (history and user
    /// custom TOML specs are always retained), and installed executables not
    /// present in the catalog are still suggested with [`Self::host_cmd_description`].
    pub available_commands: Option<&'a AvailableCommands>,
    /// Localized description tag shown for host-installed commands that have no
    /// entry in `builtin.toml` or `tldr-pages` (e.g. `"本机"` / `"Local"`).
    pub host_cmd_description: Option<&'a str>,
}

/// One completion candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    /// Text shown in the dropdown list.
    pub label: String,
    /// Full replacement text for the composer input when accepted.
    pub insert_text: String,
    /// Category badge (`HIST` / `CMD` / `SUB` / `DIR` / `FILE`).
    pub kind: CompletionKind,
    /// Short optional hint (e.g. command / subcommand purpose).
    pub description: Option<String>,
    score: u32,
}

/// Result returned by [`CompletionEngine::query`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompletionResult {
    pub items: Vec<CompletionItem>,
    /// Suffix extending the current input for the highest-ranked strict prefix
    /// match (e.g. input `"git st"` → ghost `"atus"`).
    pub inline_ghost: Option<String>,
    /// Remote directory path that should be fetched asynchronously (via SSH
    /// `ls -1Ap`) so the caller can populate [`CompletionEngine::insert_remote_dir_entries`].
    pub needed_remote_dir: Option<String>,
}

struct CachedLocalDir {
    dir: PathBuf,
    fetched_at: Instant,
    entries: Vec<(String, bool)>,
}

struct CachedRemoteDir {
    fetched_at: Instant,
    entries: Vec<RemoteEntryHint>,
}

/// Stateful completion engine with local & remote directory caches and
/// interactive popup selection state.
pub struct CompletionEngine {
    local_dir_cache: Option<CachedLocalDir>,
    remote_dir_cache: HashMap<String, CachedRemoteDir>,
    pending_remote_dir: Option<String>,
    pub items: Vec<CompletionItem>,
    /// Monotonically bumped whenever `items` is updated or cleared (lets the UI
    /// avoid cloning up to 512 completion items on steady-state frames).
    pub items_rev: u64,
    pub inline_ghost: Option<String>,
    pub selected: usize,
    pub open: bool,
    /// True only after the user explicitly moved selection with `↑`/`↓` inside
    /// the open popup. When true, pressing `Enter` confirms the highlighted
    /// completion and executes it immediately; when false, `Enter` runs the
    /// raw typed command without hijacking it.
    pub user_navigated: bool,
    last_input: String,
}

impl Default for CompletionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl CompletionEngine {
    pub fn new() -> Self {
        Self {
            local_dir_cache: None,
            remote_dir_cache: HashMap::new(),
            pending_remote_dir: None,
            items: Vec::new(),
            items_rev: 0,
            inline_ghost: None,
            selected: 0,
            open: false,
            user_navigated: false,
            last_input: String::new(),
        }
    }

    /// Close the completion popup and reset keyboard navigation state.
    pub fn dismiss(&mut self) {
        self.open = false;
        self.selected = 0;
        self.user_navigated = false;
    }

    /// Clear popup, selection, and inline ghost (e.g. after submitting a command).
    pub fn reset(&mut self) {
        self.open = false;
        self.selected = 0;
        self.user_navigated = false;
        self.items.clear();
        self.items_rev = self.items_rev.wrapping_add(1);
        self.inline_ghost = None;
        self.last_input.clear();
    }

    /// Move selection inside the open popup (`delta = -1` for Up, `+1` for Down).
    pub fn move_selection(&mut self, delta: isize) -> bool {
        if !self.open || self.items.is_empty() {
            return false;
        }
        let len = self.items.len() as isize;
        let next = (self.selected as isize + delta).rem_euclid(len) as usize;
        self.selected = next;
        self.user_navigated = true;
        true
    }

    /// Currently highlighted completion item, if any.
    pub fn selected_item(&self) -> Option<&CompletionItem> {
        if self.items.is_empty() {
            return None;
        }
        self.items
            .get(self.selected)
            .or_else(|| self.items.first())
    }

    /// Cache remote directory entries returned by an async SSH probe.
    pub fn insert_remote_dir_entries(&mut self, dir: String, entries: Vec<RemoteEntryHint>) {
        if self.pending_remote_dir.as_deref() == Some(dir.as_str()) {
            self.pending_remote_dir = None;
        }
        if self.remote_dir_cache.len() >= 32 {
            // Evict the stalest entry to stay bounded.
            if let Some(oldest_key) = self
                .remote_dir_cache
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| k.clone())
            {
                self.remote_dir_cache.remove(&oldest_key);
            }
        }
        self.remote_dir_cache.insert(
            dir,
            CachedRemoteDir {
                fetched_at: Instant::now(),
                entries,
            },
        );
    }

    /// Clear in-flight tracking if a remote probe failed or timed out.
    pub fn clear_pending_remote_dir(&mut self, dir: &str) {
        if self.pending_remote_dir.as_deref() == Some(dir) {
            self.pending_remote_dir = None;
        }
    }

    /// Recompute completions for `input` and update popup visibility.
    /// Returns `Some(remote_dir)` when an async SSH directory probe should be
    /// launched to populate path suggestions (e.g. after typing `cd /`).
    pub fn update(
        &mut self,
        input: &str,
        ctx: &CompletionContext<'_>,
        auto_open: bool,
    ) -> Option<String> {
        self.last_input = input.to_string();
        self.user_navigated = false;
        if input.trim().is_empty() {
            if !self.items.is_empty() {
                self.items.clear();
                self.items_rev = self.items_rev.wrapping_add(1);
            }
            self.inline_ghost = None;
            self.selected = 0;
            self.open = false;
            return None;
        }

        let catalog = global_catalog();
        let res = self.query_with_catalog(input, ctx, &catalog);
        self.items = res.items;
        self.items_rev = self.items_rev.wrapping_add(1);
        self.inline_ghost = res.inline_ghost;
        if self.items.is_empty() {
            self.selected = 0;
            self.open = false;
        } else {
            self.selected = 0;
            if auto_open {
                self.open = true;
            }
        }

        if let Some(dir) = res.needed_remote_dir {
            if self.pending_remote_dir.as_deref() != Some(dir.as_str()) {
                self.pending_remote_dir = Some(dir.clone());
                return Some(dir);
            }
        }
        None
    }

    /// Query completions against the global declarative TOML + community catalog.
    pub fn query(&mut self, input: &str, ctx: &CompletionContext<'_>) -> CompletionResult {
        let catalog = global_catalog();
        self.query_with_catalog(input, ctx, &catalog)
    }

    /// Query completions against an explicit [`CompletionCatalog`].
    pub fn query_with_catalog(
        &mut self,
        input: &str,
        ctx: &CompletionContext<'_>,
        catalog: &CompletionCatalog,
    ) -> CompletionResult {
        let trimmed_start = input.trim_start();
        if trimmed_start.is_empty() {
            return CompletionResult::default();
        }

        let mut candidates: Vec<CompletionItem> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut needed_remote_dir: Option<String> = None;

        // 1. Session blocks (most recent first) & global history
        let mut push_history = |cmd: &str, base_bonus: u32| {
            let cmd = cmd.trim();
            if cmd.is_empty() {
                return;
            }
            if let Some(match_score) = score_match(trimmed_start, cmd)
                && seen.insert(cmd.to_string())
            {
                candidates.push(CompletionItem {
                    label: cmd.to_string(),
                    insert_text: cmd.to_string(),
                    kind: CompletionKind::History,
                    description: None,
                    score: base_bonus + match_score,
                });
            }
        };

        for (idx, cmd) in ctx.session_commands.iter().rev().enumerate() {
            let recency = 80u32.saturating_sub((idx as u32) * 3);
            push_history(cmd, 900 + recency);
        }
        for (idx, cmd) in ctx.history.iter().enumerate().take(240) {
            let recency = 60u32.saturating_sub((idx as u32) / 4);
            push_history(cmd, 800 + recency);
        }

        // 1b. Saved code snippets (matched by either snippet name or command text)
        for snip in ctx.snippets {
            let cmd = snip.command.trim();
            if cmd.is_empty() {
                continue;
            }
            let name_score = if snip.name.trim().is_empty() {
                None
            } else {
                score_match(trimmed_start, snip.name.trim())
            };
            let cmd_score = score_match(trimmed_start, cmd);
            let best = match (name_score, cmd_score) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(s) = best
                && seen.insert(cmd.to_string())
            {
                let fav_bonus = if snip.favorite { 25 } else { 0 };
                let label = if cmd.contains('\n') {
                    cmd.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ↵ ")
                } else {
                    cmd.to_string()
                };
                let trimmed_name = snip.name.trim();
                let desc = (!trimmed_name.is_empty() && trimmed_name != cmd)
                    .then(|| trimmed_name.to_string());
                candidates.push(CompletionItem {
                    label,
                    insert_text: cmd.to_string(),
                    kind: CompletionKind::Snippet,
                    description: desc,
                    score: 860 + fav_bonus + s,
                });
            }
        }

        // Tokenize the line while keeping track of trailing space.
        let ends_with_space = input.ends_with(' ');
        let tokens: Vec<&str> = trimmed_start.split_whitespace().collect();

        if tokens.len() == 1 && !ends_with_space {
            // Built-in Blocks slash commands (e.g. `/agent`)
            let prefix = tokens[0];
            if prefix.starts_with('/') {
                for spec in SLASH_COMMANDS {
                    if let Some(s) = score_match(prefix, spec.name) {
                        let insert = if spec.takes_args {
                            format!("{} ", spec.name)
                        } else {
                            spec.name.to_string()
                        };
                        if seen.insert(insert.clone()) {
                            candidates.push(CompletionItem {
                                label: spec.name.to_string(),
                                insert_text: insert,
                                kind: CompletionKind::Slash,
                                description: Some(spec.description.to_string()),
                                score: 920 + s,
                            });
                        }
                    }
                }
            }

            // Completing the primary command name from TOML + tldr catalog,
            // filtered to executables & built-ins present on the target host
            // (user custom TOML specs always pass through).
            let avail_filter = ctx.available_commands.filter(|a| !a.is_empty());
            for spec in catalog.commands() {
                if !spec.user_defined
                    && let Some(avail) = avail_filter
                    && !avail.contains(&spec.name)
                {
                    continue;
                }
                if let Some(s) = score_match(prefix, &spec.name)
                    && seen.insert(spec.name.clone())
                {
                    let desc = if spec.description.is_empty() {
                        None
                    } else {
                        Some(spec.description.clone())
                    };
                    // Curated commands with rich descriptions/subcommands rank
                    // slightly above bare community stubs on ties.
                    let curated_bonus = if !spec.subcommands.is_empty()
                        || spec.complete_path != PathCompletionMode::None
                    {
                        20
                    } else {
                        0
                    };
                    candidates.push(CompletionItem {
                        label: spec.name.clone(),
                        insert_text: spec.name.clone(),
                        kind: CompletionKind::Command,
                        description: desc,
                        score: 640 + curated_bonus + s,
                    });
                }
            }

            // Also suggest executables installed on the host that are not in
            // `builtin.toml` or `tldr-pages`, tagged with `host_cmd_description`
            // (e.g. "本机" / "Local"). For 1-char prefixes require a strict
            // prefix match so OS internals don't flood the menu.
            if let Some(avail) = avail_filter {
                let host_desc = ctx.host_cmd_description.unwrap_or("Local");
                let min_score = if prefix.len() <= 1 { 85 } else { 55 };
                for cmd in avail.iter() {
                    if let Some(s) = score_match(prefix, cmd)
                        && s >= min_score
                        && seen.insert(cmd.to_string())
                    {
                        candidates.push(CompletionItem {
                            label: cmd.to_string(),
                            insert_text: cmd.to_string(),
                            kind: CompletionKind::Command,
                            description: Some(host_desc.to_string()),
                            score: 540 + s,
                        });
                    }
                }
            }
        } else if !tokens.is_empty() {
            let (prefix_line, active_tok): (String, &str) = if ends_with_space {
                (input.to_string(), "")
            } else {
                let last_tok = *tokens.last().unwrap();
                let cut = input.len().saturating_sub(last_tok.len());
                (input[..cut].to_string(), last_tok)
            };

            let (subs, spec_path_mode, editing_subcmd) =
                catalog.resolve_context(&tokens, ends_with_space);

            // 2. Subcommand / flag completions from TOML spec
            let mut matched_subcmds = 0usize;
            if editing_subcmd {
                for sub in subs {
                    let matched = if active_tok.is_empty() {
                        Some(40)
                    } else {
                        score_match(active_tok, &sub.name)
                    };
                    if let Some(s) = matched {
                        matched_subcmds += 1;
                        let insert = format!("{prefix_line}{}", sub.name);
                        if seen.insert(insert.clone()) {
                            let desc = if sub.description.is_empty() {
                                None
                            } else {
                                Some(sub.description.clone())
                            };
                            candidates.push(CompletionItem {
                                label: sub.name.clone(),
                                insert_text: insert,
                                kind: CompletionKind::Subcommand,
                                description: desc,
                                score: 740 + s,
                            });
                        }
                    }
                }
            }

            // 3. Smart path completion:
            //    - Triggered whenever the TOML spec declares `complete_path != None`,
            //    - Triggered automatically whenever the user explicitly types a
            //      path-like token (`/`, `\`, `./`, `../`, `~/`), OR
            //    - Default shell behavior: for any argument position after a
            //      command (e.g. `open `, `open Cargo`, `bat README`, `python3 app`)
            //      where subcommands aren't being listed (or didn't match the
            //      typed prefix), complete files & directories in the current
            //      working directory without requiring `./`!
            let explicit_path_token = active_tok.contains('/')
                || active_tok.contains('\\')
                || active_tok == "~"
                || active_tok == "."
                || active_tok == "..";

            let root_cmd = tokens[0];
            let no_path_cmd = matches!(
                root_cmd,
                "pwd" | "clear" | "cls" | "clear-host" | "exit" | "logout" | "whoami" | "uptime"
                    | "history" | "/agent"
            );
            let fallback_cwd_paths = !no_path_cmd
                && (!editing_subcmd || (!active_tok.is_empty() && matched_subcmds == 0));

            let effective_path_mode = if spec_path_mode != PathCompletionMode::None {
                spec_path_mode
            } else if explicit_path_token || fallback_cwd_paths {
                PathCompletionMode::All
            } else {
                PathCompletionMode::None
            };

            if effective_path_mode != PathCompletionMode::None && !active_tok.starts_with('-') {
                let dirs_only = effective_path_mode == PathCompletionMode::Dirs;
                let (path_items, needed) =
                    self.complete_paths(&prefix_line, active_tok, dirs_only, ctx);
                if needed_remote_dir.is_none() {
                    needed_remote_dir = needed;
                }
                for item in path_items {
                    if seen.insert(item.insert_text.clone()) {
                        candidates.push(item);
                    }
                }
            }
        }

        // Keep exact matches (e.g. a completely typed command like `git` or
        // file like `ls README.md`) pinned at position #1 instead of dropping
        // them, while balancing the default visible top 8 items (max 4 history
        // + max 4 non-history when both exceed 4) and keeping ALL remaining
        // candidates right after so the popup can virtually scroll through the
        // entire list.
        let is_exact = |item: &CompletionItem| -> bool {
            item.insert_text == input || item.insert_text == trimmed_start
        };
        let sort_items = |items: &mut Vec<CompletionItem>| {
            items.sort_by(|a, b| {
                is_exact(b)
                    .cmp(&is_exact(a))
                    .then_with(|| b.score.cmp(&a.score))
                    .then_with(|| a.label.len().cmp(&b.label.len()))
                    .then_with(|| a.label.cmp(&b.label))
            });
        };

        let (mut history_items, mut other_items): (Vec<CompletionItem>, Vec<CompletionItem>) =
            candidates
                .into_iter()
                .partition(|item| item.kind == CompletionKind::History);

        sort_items(&mut history_items);
        sort_items(&mut other_items);

        let (hist_first, other_first) = if history_items.len() > MAX_PER_GROUP_IN_FIRST_PAGE
            && other_items.len() > MAX_PER_GROUP_IN_FIRST_PAGE
        {
            (MAX_PER_GROUP_IN_FIRST_PAGE, MAX_PER_GROUP_IN_FIRST_PAGE)
        } else if history_items.len() <= MAX_PER_GROUP_IN_FIRST_PAGE {
            let h = history_items.len();
            (
                h,
                DEFAULT_VISIBLE_COMPLETIONS
                    .saturating_sub(h)
                    .min(other_items.len()),
            )
        } else {
            let o = other_items.len();
            (
                DEFAULT_VISIBLE_COMPLETIONS
                    .saturating_sub(o)
                    .min(history_items.len()),
                o,
            )
        };

        let hist_tail = history_items.split_off(hist_first);
        let other_tail = other_items.split_off(other_first);

        let mut first_page = Vec::with_capacity(history_items.len() + other_items.len());
        first_page.extend(history_items);
        first_page.extend(other_items);
        sort_items(&mut first_page);

        let mut rest_items = Vec::with_capacity(hist_tail.len() + other_tail.len());
        rest_items.extend(hist_tail);
        rest_items.extend(other_tail);
        sort_items(&mut rest_items);

        let mut candidates = first_page;
        candidates.extend(rest_items);
        candidates.truncate(MAX_TOTAL_COMPLETIONS);

        // Inline ghost text: strict case-sensitive prefix match on the top item.
        let inline_ghost = candidates
            .iter()
            .find(|c| c.insert_text.starts_with(input) && c.insert_text.len() > input.len())
            .map(|c| c.insert_text[input.len()..].to_string());

        CompletionResult {
            items: candidates,
            inline_ghost,
            needed_remote_dir,
        }
    }

    fn complete_paths(
        &mut self,
        prefix_line: &str,
        active_tok: &str,
        dirs_only: bool,
        ctx: &CompletionContext<'_>,
    ) -> (Vec<CompletionItem>, Option<String>) {
        let mut out = Vec::new();
        let sep = if active_tok.contains('\\') { '\\' } else { '/' };

        // Special-case bare `~` → suggest `~/` cleanly, or split on last slash.
        let (dir_prefix, name_prefix) = if active_tok == "~" {
            ("~/", "")
        } else {
            match active_tok.rfind(['/', '\\']) {
                Some(pos) => (&active_tok[..=pos], &active_tok[pos + 1..]),
                None => ("", active_tok),
            }
        };

        // Remote SSH pane: resolve the target remote directory (e.g. `cd /` → `/`,
        // `ls /etc/` → `/etc`, `cd ~/app/` → `~/app`), check both SFTP listing
        // and our per-pane remote dir cache, and request an async probe on miss.
        if ctx.is_remote {
            let target_dir = resolve_remote_dir(ctx.cwd, dir_prefix);

            // 1. Check live SFTP entries if SFTP happens to sit on `target_dir`.
            let sftp_entries: Option<&[RemoteEntryHint]> = ctx
                .remote_dir
                .filter(|(sftp_path, _)| normalize_posix_path(sftp_path) == target_dir)
                .map(|(_, entries)| entries);

            // 2. Otherwise check our per-directory SSH cache.
            let cached_entries: Option<Vec<RemoteEntryHint>> = if sftp_entries.is_some() {
                None
            } else {
                self.remote_dir_cache
                    .get(&target_dir)
                    .filter(|c| c.fetched_at.elapsed() < REMOTE_DIR_CACHE_TTL)
                    .map(|c| c.entries.clone())
            };

            let entries_slice: Option<&[RemoteEntryHint]> =
                sftp_entries.or(cached_entries.as_deref());

            let Some(entries) = entries_slice else {
                let needed = ctx.remote_path_completion.then_some(target_dir);
                return (out, needed);
            };

            for entry in entries {
                if dirs_only && !entry.is_dir {
                    continue;
                }
                if entry.name.starts_with('.') && !name_prefix.starts_with('.') {
                    continue;
                }
                let matched = if name_prefix.is_empty() {
                    Some(40)
                } else {
                    score_match(name_prefix, &entry.name)
                };
                if let Some(s) = matched {
                    let suffix = if entry.is_dir { "/" } else { "" };
                    let display = format!("{dir_prefix}{}{suffix}", entry.name);
                    let quoted = quote_if_needed(&display);
                    // Boost explicit directory queries (`cd /`) so remote
                    // filesystem entries surface immediately above stale history.
                    let explicit_bonus = if !dir_prefix.is_empty() { 140 } else { 0 };
                    out.push(CompletionItem {
                        label: display,
                        insert_text: format!("{prefix_line}{quoted}"),
                        kind: if entry.is_dir {
                            CompletionKind::Directory
                        } else {
                            CompletionKind::File
                        },
                        description: None,
                        score: if entry.is_dir {
                            760 + explicit_bonus + s
                        } else {
                            720 + explicit_bonus + s
                        },
                    });
                }
            }
            return (out, None);
        }

        // Local pane: resolve `/`, `C:\`, `~/`, `./`, `../`, or `cwd`-relative
        // directory directly with a 2-second cache.
        let Some(search_dir) = resolve_local_dir(ctx.cwd, ctx.local_home, dir_prefix) else {
            return (out, None);
        };
        let entries = self.read_local_dir_cached(&search_dir);

        for (name, is_dir) in entries {
            if dirs_only && !is_dir {
                continue;
            }
            if name.starts_with('.') && !name_prefix.starts_with('.') {
                continue;
            }
            let matched = if name_prefix.is_empty() {
                Some(40)
            } else {
                score_match(name_prefix, &name)
            };
            if let Some(s) = matched {
                let suffix = if is_dir {
                    sep.to_string()
                } else {
                    String::new()
                };
                let display = format!("{dir_prefix}{name}{suffix}");
                let quoted = quote_if_needed(&display);
                let explicit_bonus = if !dir_prefix.is_empty() { 140 } else { 0 };
                out.push(CompletionItem {
                    label: display,
                    insert_text: format!("{prefix_line}{quoted}"),
                    kind: if is_dir {
                        CompletionKind::Directory
                    } else {
                        CompletionKind::File
                    },
                    description: None,
                    score: if is_dir {
                        760 + explicit_bonus + s
                    } else {
                        720 + explicit_bonus + s
                    },
                });
            }
        }
        (out, None)
    }

    fn read_local_dir_cached(&mut self, dir: &Path) -> Vec<(String, bool)> {
        if let Some(cache) = &self.local_dir_cache
            && cache.dir == dir
            && cache.fetched_at.elapsed() < LOCAL_DIR_CACHE_TTL
        {
            return cache.entries.clone();
        }
        let mut entries = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for entry in rd.flatten().take(240) {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                entries.push((name, is_dir));
            }
        }
        self.local_dir_cache = Some(CachedLocalDir {
            dir: dir.to_path_buf(),
            fetched_at: Instant::now(),
            entries: entries.clone(),
        });
        entries
    }
}

/// Resolve a remote POSIX directory path from `(cwd, dir_prefix)`.
/// Examples:
/// - `(Some("/home/ubuntu"), "/")` → `"/"`
/// - `(Some("/home/ubuntu"), "/etc/")` → `"/etc"`
/// - `(Some("/home/ubuntu"), "app/")` → `"/home/ubuntu/app"`
/// - `(Some("/home/ubuntu"), "~/")` → `"~"`
/// - `(None, "")` → `"."`
pub fn resolve_remote_dir(cwd: Option<&str>, dir_prefix: &str) -> String {
    if dir_prefix.is_empty() {
        return cwd
            .filter(|c| !c.is_empty())
            .map(normalize_posix_path)
            .unwrap_or_else(|| ".".to_string());
    }
    if dir_prefix.starts_with('/') {
        return normalize_posix_path(dir_prefix);
    }
    if dir_prefix == "~/" || dir_prefix == "~" {
        return "~".to_string();
    }
    if let Some(rest) = dir_prefix.strip_prefix("~/") {
        let trimmed = rest.trim_end_matches('/');
        if trimmed.is_empty() {
            return "~".to_string();
        }
        return format!("~/{trimmed}");
    }
    match cwd.filter(|c| !c.is_empty()) {
        Some(base) => {
            let joined = format!("{}/{}", base.trim_end_matches('/'), dir_prefix);
            normalize_posix_path(&joined)
        }
        None => normalize_posix_path(dir_prefix),
    }
}

/// Parse output of POSIX `ls -1Ap -- <dir>` into [`RemoteEntryHint`] entries
/// (directories carry a trailing `/` from `-p`).
pub fn parse_ls_1ap_output(output: &str) -> Vec<RemoteEntryHint> {
    let mut entries = Vec::new();
    for raw_line in output.lines().take(240) {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line == "." || line == ".." || line == "./" || line == "../" {
            continue;
        }
        if let Some(dir_name) = line.strip_suffix('/') {
            if !dir_name.is_empty() {
                entries.push(RemoteEntryHint {
                    name: dir_name.to_string(),
                    is_dir: true,
                });
            }
        } else {
            entries.push(RemoteEntryHint {
                name: line.to_string(),
                is_dir: false,
            });
        }
    }
    entries
}

/// Build a safe POSIX shell command that lists `dir` via `ls -1Ap` for remote
/// Blocks path completion (`~` is expanded outside single quotes).
pub fn build_remote_ls_command(dir: &str) -> String {
    if dir == "~" {
        return "ls -1Ap -- \"$HOME\" 2>/dev/null".to_string();
    }
    if let Some(rest) = dir.strip_prefix("~/") {
        let quoted = posix_single_quote(rest);
        return format!("ls -1Ap -- \"$HOME\"/{quoted} 2>/dev/null");
    }
    let quoted = posix_single_quote(dir);
    format!("ls -1Ap -- {quoted} 2>/dev/null")
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn normalize_posix_path(p: &str) -> String {
    if p == "/" {
        return "/".to_string();
    }
    let is_abs = p.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(&last) = stack.last() {
                    if last != ".." && last != "~" {
                        stack.pop();
                    } else if !is_abs {
                        stack.push("..");
                    }
                } else if !is_abs {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }
    if is_abs {
        if stack.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", stack.join("/"))
        }
    } else if stack.is_empty() {
        ".".to_string()
    } else {
        stack.join("/")
    }
}

fn resolve_local_dir(
    cwd: Option<&str>,
    local_home: Option<&Path>,
    dir_prefix: &str,
) -> Option<PathBuf> {
    if dir_prefix.is_empty() {
        return cwd.filter(|c| !c.is_empty()).map(PathBuf::from);
    }
    if let Some(rest) = dir_prefix
        .strip_prefix("~/")
        .or_else(|| dir_prefix.strip_prefix("~\\"))
    {
        let home = local_home?;
        return Some(if rest.is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        });
    }
    if dir_prefix == "~" {
        return local_home.map(Path::to_path_buf);
    }
    let p = Path::new(dir_prefix);
    if p.is_absolute() || dir_prefix.starts_with('/') || dir_prefix.starts_with('\\') {
        return Some(p.to_path_buf());
    }
    let base = cwd.filter(|c| !c.is_empty())?;
    Some(Path::new(base).join(p))
}

fn quote_if_needed(path: &str) -> String {
    if path.contains(' ') {
        format!("\"{path}\"")
    } else {
        path.to_string()
    }
}

/// Score how well `query` matches `candidate`.
/// - Exact case-sensitive match: `130`
/// - Exact case-insensitive match: `115`
/// - Exact case-sensitive prefix: `100`
/// - Case-insensitive prefix: `85`
/// - Substring match: `55`
/// - Case-insensitive subsequence match: `30`
fn score_match(query: &str, candidate: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(10);
    }
    if candidate == query {
        return Some(130);
    }
    if candidate.starts_with(query) {
        return Some(100);
    }
    let q_low = query.to_ascii_lowercase();
    let c_low = candidate.to_ascii_lowercase();
    if c_low == q_low {
        return Some(115);
    }
    if c_low.starts_with(&q_low) {
        return Some(85);
    }
    if c_low.contains(&q_low) {
        return Some(55);
    }
    let mut qi = q_low.chars();
    let mut current = qi.next()?;
    for ch in c_low.chars() {
        if ch == current {
            match qi.next() {
                Some(next) => current = next,
                None => return Some(30),
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_ranks_session_history_and_sets_inline_ghost() {
        let mut engine = CompletionEngine::new();
        let session = vec!["git status".to_string(), "git diff --stat".to_string()];
        let history = vec!["git stash pop".to_string()];
        let ctx = CompletionContext {
            session_commands: &session,
            history: &history,
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: true,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        let res = engine.query("git st", &ctx);
        assert!(!res.items.is_empty());
        assert_eq!(res.items[0].insert_text, "git status");
        assert_eq!(res.items[0].kind, CompletionKind::History);
        assert_eq!(res.inline_ghost.as_deref(), Some("atus"));
    }

    #[test]
    fn completion_suggests_toml_subcommands_and_nested_subcommands() {
        let mut engine = CompletionEngine::new();
        let ctx = CompletionContext {
            session_commands: &[],
            history: &[],
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: true,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        let docker = engine.query("docker co", &ctx);
        assert!(
            docker
                .items
                .iter()
                .any(|i| i.insert_text == "docker compose" && i.kind == CompletionKind::Subcommand)
        );

        let compose = engine.query("docker compose u", &ctx);
        assert!(
            compose
                .items
                .iter()
                .any(|i| i.insert_text == "docker compose up -d")
        );
    }

    #[test]
    fn remote_cd_slash_requests_root_probe_and_uses_cached_entries() {
        let mut engine = CompletionEngine::new();
        let ctx = CompletionContext {
            session_commands: &[],
            history: &[],
            snippets: &[],
            cwd: Some("/home/ubuntu"),
            local_home: None,
            is_remote: true,
            remote_path_completion: true,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        // First query for `cd /` has a cache miss and asks caller to probe `/`.
        let needed = engine.update("cd /", &ctx, true);
        assert_eq!(needed.as_deref(), Some("/"));

        // Feed parsed `ls -1Ap /` output into cache and re-query.
        let parsed = parse_ls_1ap_output("bin/\netc/\nvar/\nREADME.txt\n");
        engine.insert_remote_dir_entries("/".to_string(), parsed);

        let needed_again = engine.update("cd /", &ctx, true);
        assert_eq!(needed_again, None);
        assert!(engine.items.iter().any(|i| i.insert_text == "cd /etc/"));
        // `cd` has `complete_path = "dirs"`, so files like README.txt are excluded.
        assert!(!engine.items.iter().any(|i| i.label.contains("README")));
    }

    #[test]
    fn move_selection_sets_user_navigated_and_update_resets_it() {
        let mut engine = CompletionEngine::new();
        let ctx = CompletionContext {
            session_commands: &[],
            history: &[],
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        engine.update("git ", &ctx, true);
        assert!(engine.open);
        assert!(!engine.user_navigated);

        assert!(engine.move_selection(1));
        assert!(engine.user_navigated);
        assert_eq!(engine.selected, 1);

        // Typing resets `user_navigated` so plain Enter runs typed text.
        engine.update("git s", &ctx, true);
        assert!(!engine.user_navigated);
    }

    #[test]
    fn resolve_remote_dir_and_ls_command_handle_root_and_tilde() {
        assert_eq!(resolve_remote_dir(Some("/home/dev"), "/"), "/");
        assert_eq!(resolve_remote_dir(Some("/home/dev"), "/etc/nginx/"), "/etc/nginx");
        assert_eq!(resolve_remote_dir(Some("/home/dev"), "../"), "/home");
        assert_eq!(resolve_remote_dir(Some("/home/dev"), "~/"), "~");
        assert_eq!(
            build_remote_ls_command("/"),
            "ls -1Ap -- '/' 2>/dev/null"
        );
        assert_eq!(
            build_remote_ls_command("~"),
            "ls -1Ap -- \"$HOME\" 2>/dev/null"
        );
    }

    #[test]
    fn available_commands_filters_uninstalled_but_keeps_history_and_user_specs() {
        let mut engine = CompletionEngine::new();
        let dir = std::env::temp_dir().join(format!(
            "crabport-blocks-user-filter-{}",
            std::process::id()
        ));
        let comp_dir = dir.join("completions");
        let _ = std::fs::create_dir_all(&comp_dir);
        std::fs::write(
            comp_dir.join("custom.toml"),
            "[[command]]\nname = \"mydeploy\"\ndescription = \"custom deploy alias\"\n",
        )
        .unwrap();
        let catalog = CompletionCatalog::load_from_dir(Some(&dir));
        let _ = std::fs::remove_dir_all(&dir);

        let installed = AvailableCommands::from_names(
            vec!["git".into(), "grep".into(), "crabtool".into()],
            true,
        );
        let history = vec!["gradle build".to_string()];
        let ctx = CompletionContext {
            session_commands: &[],
            history: &history,
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: Some(&installed),
            host_cmd_description: Some("本机"),
        };

        // `git` is installed → kept; `gzip` is not installed → filtered out;
        // `gradle build` came from history → kept.
        let res = engine.query_with_catalog("g", &ctx, &catalog);
        assert!(res.items.iter().any(|i| i.insert_text == "git"));
        assert!(res.items.iter().any(|i| i.insert_text == "gradle build"));
        assert!(!res.items.iter().any(|i| i.insert_text == "gzip"));

        // `crabtool` is installed on the host but absent from builtin/tldr →
        // still suggested with description "本机".
        let local_only = engine.query_with_catalog("crabt", &ctx, &catalog);
        let item = local_only
            .items
            .iter()
            .find(|i| i.insert_text == "crabtool")
            .expect("host-installed non-tldr command should be suggested");
        assert_eq!(item.description.as_deref(), Some("本机"));

        // `mydeploy` came from user custom TOML → kept even though not in PATH.
        let custom = engine.query_with_catalog("myde", &ctx, &catalog);
        assert!(custom.items.iter().any(|i| i.insert_text == "mydeploy"));
    }

    #[test]
    fn caps_history_and_command_completions_at_four_each_when_both_exceed_four() {
        let mut engine = CompletionEngine::new();
        let history: Vec<String> = (1..=7).map(|i| format!("git custom-hist-{i}")).collect();
        let ctx = CompletionContext {
            session_commands: &[],
            history: &history,
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        // `git ` has many built-in subcommands (> 4) AND 7 matching history items (> 4).
        // The default visible first page (top 8) balances 4 history + 4 completions,
        // while all remaining items follow right after for virtualized scrolling.
        let res = engine.query("git ", &ctx);
        assert!(res.items.len() > 8);
        let top8 = &res.items[..8];
        let hist_count = top8
            .iter()
            .filter(|i| i.kind == CompletionKind::History)
            .count();
        let comp_count = top8
            .iter()
            .filter(|i| i.kind != CompletionKind::History)
            .count();
        assert_eq!(hist_count, 4);
        assert_eq!(comp_count, 4);
    }

    #[test]
    fn lets_larger_group_fill_remaining_slots_when_other_has_fewer_than_four() {
        let mut engine = CompletionEngine::new();
        let history = vec![
            "git custom-hist-1".to_string(),
            "git custom-hist-2".to_string(),
        ];
        let ctx = CompletionContext {
            session_commands: &[],
            history: &history,
            snippets: &[],
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        // 2 history items + many git subcommands -> top 8 has 2 history + 6 completions,
        // plus remaining git subcommands available via scrolling.
        let res = engine.query("git ", &ctx);
        assert!(res.items.len() > 8);
        let top8 = &res.items[..8];
        let hist_count = top8
            .iter()
            .filter(|i| i.kind == CompletionKind::History)
            .count();
        let comp_count = top8
            .iter()
            .filter(|i| i.kind != CompletionKind::History)
            .count();
        assert_eq!(hist_count, 2);
        assert_eq!(comp_count, 6);
    }

    #[test]
    fn completes_cwd_files_after_space_for_open_and_unlisted_commands_without_dot_slash() {
        let dir = std::env::temp_dir().join(format!(
            "crabport-blocks-cwd-comp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::write(dir.join("README.md"), "# hi\n").unwrap();
        let dir_str = dir.to_string_lossy().to_string();

        let mut engine = CompletionEngine::new();
        let ctx = CompletionContext {
            session_commands: &[],
            history: &[],
            snippets: &[],
            cwd: Some(&dir_str),
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        // `open ` completes current-directory files & folders without `./`.
        let open_space = engine.query("open ", &ctx);
        assert!(open_space.items.iter().any(|i| i.insert_text == "open README.md"));
        assert!(open_space.items.iter().any(|i| i.label == "notes/"));

        // `open REA` narrows down to `README.md`.
        let open_prefix = engine.query("open REA", &ctx);
        assert!(open_prefix.items.iter().any(|i| i.insert_text == "open README.md"));

        // Even a command not listed in `builtin.toml` completes cwd entries after space.
        let custom_cmd = engine.query("mycustomviewer ", &ctx);
        assert!(
            custom_cmd
                .items
                .iter()
                .any(|i| i.insert_text == "mycustomviewer README.md")
        );

        // Chained directory completion: `ls no` -> `ls notes/` -> lists inside `notes/`,
        // and completely typed `ls notes/todo.txt` stays pinned at index 0.
        std::fs::write(dir.join("notes").join("todo.txt"), "buy milk\n").unwrap();
        let step1 = engine.query("ls no", &ctx);
        assert!(step1.items.iter().any(|i| i.insert_text == "ls notes/"));

        let step2 = engine.query("ls notes/", &ctx);
        assert!(
            step2
                .items
                .iter()
                .any(|i| i.insert_text == "ls notes/todo.txt")
        );

        let step3 = engine.query("ls notes/todo.txt", &ctx);
        assert_eq!(
            step3.items.first().map(|i| i.insert_text.as_str()),
            Some("ls notes/todo.txt")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_exact_typed_command_first_and_matches_snippets_by_name_or_command() {
        let mut engine = CompletionEngine::new();
        let history = vec!["git status".to_string()];
        let snippets = vec![
            SnippetHint {
                name: "部署生产".to_string(),
                command: "docker compose up -d\ndocker ps".to_string(),
                favorite: true,
            },
            SnippetHint {
                name: "Clean target".to_string(),
                command: "cargo clean".to_string(),
                favorite: false,
            },
        ];
        let ctx = CompletionContext {
            session_commands: &[],
            history: &history,
            snippets: &snippets,
            cwd: None,
            local_home: None,
            is_remote: false,
            remote_path_completion: false,
            remote_dir: None,
            available_commands: None,
            host_cmd_description: None,
        };

        // Completely typed `git` stays pinned at position 0.
        let exact = engine.query("git", &ctx);
        assert_eq!(
            exact.items.first().map(|i| i.insert_text.as_str()),
            Some("git")
        );

        // Snippet matched by Chinese name (`部署`).
        let by_name = engine.query("部署", &ctx);
        let snip = by_name
            .items
            .iter()
            .find(|i| i.kind == CompletionKind::Snippet)
            .expect("snippet should match by name");
        assert_eq!(snip.insert_text, "docker compose up -d\ndocker ps");
        assert_eq!(snip.label, "docker compose up -d ↵ docker ps");
        assert_eq!(snip.description.as_deref(), Some("部署生产"));

        // Snippet matched by command text (`cargo cl`).
        let by_cmd = engine.query("cargo cl", &ctx);
        assert!(by_cmd.items.iter().any(|i| {
            i.kind == CompletionKind::Snippet && i.insert_text == "cargo clean"
        }));
    }
}
