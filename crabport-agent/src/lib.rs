//! The CrabPort agent: everything the built-in assistant does *beyond*
//! talking — the prompt it runs under, the tools it may call, and the
//! implementations behind those tools (captured and visible command
//! execution, local file reads, HTTP fetches, tunnel lifecycle, SFTP).
//!
//! Free of GPUI by construction: the UI implements [`session::AgentSession`]
//! over its terminal view and shared handles, and [`agent::Agent`] runs the
//! tools — including their polling loops — on background threads. The UI only
//! awaits the result and renders it.
//!
//! Translations are resolved through the single process-wide backend in
//! [`crabport_core::i18n`], keeping language switches in sync without
//! duplicating locale tables across crates.

pub mod agent;
pub mod compaction;
pub mod fetch;
pub mod limits;
pub mod local_fs;
pub mod prompt;
pub mod session;
pub mod sftp;
pub mod shell;
pub mod text;
pub mod tools;
pub mod tunnel;

pub use agent::{Agent, Executed, ToolOutcome, ToolTable};
pub use compaction::{
    COMPACTED_HEADER, COMPACTION_PROMPT, CompactCall, CompactTurn, TurnRole, compaction_cut,
    compaction_transcript,
};
pub use prompt::{system_prompt, system_prompt_with_terminals};
pub use session::{AgentSession, RegistryTunnel, TerminalDescriptor};
pub use tools::{TOOL_NAMES, ToolKind, agent_tools};
