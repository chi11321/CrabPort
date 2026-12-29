//! Headless Warp-style command-block engine for CrabPort.
//!
//! Free of GPUI by construction (matching `crabport-terminal` and
//! `crabport-agent`), this crate owns:
//!
//! - [`engine::WarpEngine`]: per-pane command block lifecycle, OSC 133 +
//!   heuristic prompt tracking, ANSI span capture, command history navigation,
//!   and prompt CWD detection (PowerShell, cmd.exe, SSH bash/zsh/fish/Starship).
//! - [`spec::CompletionCatalog`]: declarative TOML command completion specs
//!   (`specs/builtin.toml` + user `completions/*.toml`) layered with cached
//!   community `tldr-pages` command indexes.
//! - [`completion::CompletionEngine`]: fast, low-noise command completion
//!   combining session blocks, shell history, the declarative TOML/tldr
//!   catalog, and local or async remote SSH directory entries.
//! - [`bridge::WarpAiBridge`]: thread-safe bridge handing structured Warp
//!   blocks to `crabport-agent` (`terminal_read`) and adopting out-of-band AI
//!   commands (`terminal_run`) as live Warp blocks.
//! - [`prompt`]: prompt & CWD heuristics.
//! - [`types`]: core data structures (`WarpBlock`, `WarpLine`, `WarpSpan`,
//!   `WarpBlockStatus`, `WarpSyncMsg`).

pub mod available;
pub mod bridge;
pub mod completion;
pub mod engine;
pub mod prompt;
pub mod spec;
pub mod types;

pub use available::{
    AvailableCommands, build_remote_commands_probe, local_available_commands,
    parse_remote_commands_output, refresh_local_available_commands, warm_local_available_commands,
};

pub use bridge::{PendingExternalWarpBlock, WarpAiBridge, WarpBlockAiSummary};
pub use completion::{
    CompletionContext, CompletionEngine, CompletionItem, CompletionKind, CompletionResult,
    RemoteEntryHint, build_remote_ls_command, parse_ls_1ap_output, resolve_remote_dir,
};
pub use engine::{MAX_LINES_PER_BLOCK, MAX_WARP_BLOCKS, WarpEngine, WarpEnginePrefs};
pub use prompt::{extract_cwd_from_prompt, line_matches_echoed_command, row_looks_like_prompt};
pub use spec::{
    BUILTIN_SPECS_TOML, CatalogStats, CommandSpec, CompletionCatalog, PathCompletionMode,
    SubcommandSpec, TLDR_INDEX_URLS, global_catalog, reload_global_catalog,
};
pub use types::{
    WarpBlock, WarpBlockStatus, WarpLine, WarpSpan, WarpSyncMsg, format_duration_short,
    preserve_indent_spaces,
};
