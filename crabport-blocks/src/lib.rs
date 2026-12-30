//! Headless command-block engine for CrabPort's Blocks mode.
//!
//! Free of GPUI by construction (matching `crabport-terminal` and
//! `crabport-agent`), this crate owns:
//!
//! - [`engine::BlockEngine`]: per-pane command block lifecycle, OSC 133 +
//!   heuristic prompt tracking, ANSI span capture, command history navigation,
//!   and prompt CWD detection (PowerShell, cmd.exe, SSH bash/zsh/fish/Starship).
//! - [`spec::CompletionCatalog`]: declarative TOML command completion specs
//!   (`specs/builtin.toml` + user `completions/*.toml`) layered with cached
//!   community `tldr-pages` command indexes.
//! - [`completion::CompletionEngine`]: fast, low-noise command completion
//!   combining session blocks, shell history, the declarative TOML/tldr
//!   catalog, host `PATH` discovery, and local or async remote SSH directory
//!   entries.
//! - [`bridge::BlockAiBridge`]: thread-safe bridge handing structured command
//!   blocks to `crabport-agent` (`terminal_read`) and adopting out-of-band AI
//!   commands (`terminal_run`) as live command blocks.
//! - [`prompt`]: prompt & CWD heuristics.
//! - [`types`]: core data structures (`CommandBlock`, `BlockLine`, `BlockSpan`,
//!   `BlockStatus`, `BlockSyncMsg`).

pub mod available;
pub mod bridge;
pub mod completion;
pub mod engine;
pub mod links;
pub mod prompt;
pub mod slash;
pub mod spec;
pub mod types;

pub use available::{
    AvailableCommands, build_remote_commands_probe, local_available_commands,
    parse_remote_commands_output, refresh_local_available_commands, warm_local_available_commands,
};
pub use bridge::{BlockAiBridge, BlockAiSummary, PendingExternalBlock};
pub use completion::{
    CompletionContext, CompletionEngine, CompletionItem, CompletionKind, CompletionResult,
    RemoteEntryHint, SnippetHint, build_remote_ls_command, parse_ls_1ap_output, resolve_remote_dir,
};
pub use engine::{
    BlockEngine, BlockEnginePrefs, MAX_BLOCKS, MAX_LINES_PER_BLOCK,
    extract_unexecuted_prompt_command,
};
pub use links::{
    LinkDetectContext, OutputLink, OutputLinkTarget, detect_output_links, expand_local_path_str,
    link_at_offset, parse_file_uri,
};
pub use prompt::{
    extract_command_after_prompt, extract_cwd_from_prompt, line_matches_echoed_command,
    row_looks_like_prompt,
};
pub use slash::{
    BlockSlashCommand, SLASH_COMMANDS, SlashCommandSpec, parse_slash_command, strip_agent_trigger,
};
pub use spec::{
    BUILTIN_SPECS_TOML, CatalogStats, CommandSpec, CompletionCatalog, PathCompletionMode,
    SubcommandSpec, TLDR_INDEX_URLS, global_catalog, reload_global_catalog,
};
pub use types::{
    BlockKind, BlockLine, BlockSpan, BlockStatus, BlockSyncMsg, CommandBlock,
    format_duration_short, preserve_indent_spaces,
};
