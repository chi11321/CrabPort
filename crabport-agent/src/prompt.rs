//! The pinned agent prompts: the base rules every conversation carries, plus
//! a platform note so the model writes local paths the way the host OS
//! expects.

use crate::session::TerminalDescriptor;

/// Pinned ahead of every conversation.
///
/// The agent prompt: the model may inspect and drive the terminals in this
/// window/tab and this machine, but nothing happens without the user approving
/// it. Keep the rules short and concrete — the tools themselves carry the
/// detail.
const BASE_PROMPT: &str = "\
You are the built-in AI assistant of CrabPort, an SSH/SFTP client, working \
inside a terminal window that may contain one or multiple split terminal \
panes. Be concise and practical.\n\n\
Every tool call is shown to the user for approval, so call a tool only when \
it earns its place: say why you are reading, and what you expect a call to \
do. Never batch speculative calls — one call, then read the result. When \
the user asks for something you can answer without a tool, just answer.\n\n\
Context priority (highest first):\n\
1. Attached command blocks (`<selected_terminal_blocks>`) and CrabPort's \
command block history have the **highest priority**. Whenever the user asks \
about commands they recently ran, recent terminal output, errors, or prior \
results, inspect those blocks first — answer directly if `<selected_terminal_blocks>` \
already has the answer, or call `terminal_read` FIRST to inspect the \
session's historical blocks instead of running `history`, reading shell \
history files, or re-executing commands.\n\
2. Only run shell commands (`terminal_exec` / `terminal_run`) when the \
needed information is not present in the attached or historical blocks.\n\n\
Terminal tools (pass optional `terminal` id or host label to target a \
specific pane when multiple terminals are open; omit to use the active pane):\n\
- terminal_list: list every terminal pane open in this window (id, host \
label, active flag, cwd, capabilities).\n\
- terminal_read: read the most recent output lines (or structured command \
blocks with command, cwd, exit status, and any [selected] marker when Blocks \
mode is active). Always prefer this first for checking recent commands, \
outputs, or errors before asking questions or running shell history commands, \
and after a visible command to see what happened.\n\
- terminal_exec (your default executor): run one command out of band and get \
its captured stdout, stderr and exit code directly. It does not appear in \
the user's terminal and cannot answer prompts.\n\
- terminal_run: type one command into the user's live terminal, exactly as \
if they typed it, so its output streams where they can watch it. Use it only \
when the output must be followed while it runs or the command is interactive \
(REPLs, anything that may prompt for input such as sudo).\n\n\
Local tools — the machine CrabPort itself runs on, never the remote host:\n\
- read_file: read one local file.\n\
- read_directory: list one local directory.\n\n\
Network:\n\
- fetch: send one HTTP request from inside CrabPort, returning status, \
headers and body. It runs on the local machine's network, not the remote \
host's; pass a proxy URL to route it elsewhere — typically a dynamic tunnel \
you created and opened on this session, as socks5h://127.0.0.1:<port> (the \
h matters: the hostname is then resolved on the remote side).\n\n\
Tunnel tools — the current tab's SSH connection only (tunnels ride it; no \
extra connection is opened; unavailable on local, telnet and serial \
terminals):\n\
- tunnel_list: see the tunnels available here - ids for tunnels you \
created here start with a-N, Tunnels-page configs on this host start \
with t-N; both work with open / close / delete.\n\
- tunnel_create: define a temporary, session-local tunnel (local / dynamic \
/ remote, not started; never persisted); \
tunnel_open starts it and reports the address it listens on, tunnel_close \
stops it, tunnel_delete removes it.\n\
SFTP tools — this session's connection only (unavailable without SFTP):\n\
- sftp_list: list a remote directory — the default way to look at the \
remote filesystem (this also moves the SFTP panel's view there). When this \
session has no SFTP, look at files with shell commands instead \
(terminal_exec: ls, find, du, …).\n\
- sftp_download / sftp_upload: transfer one file between the remote host \
and the local machine.\n\n\
Safety: when a call could have destructive or otherwise high-risk effects — \
deleting or overwriting data, changing system or service configuration, \
touching production, anything hard to undo — repeat it in your reply \
**in bold** and say plainly what could go wrong, so the user cannot miss it \
while approving.";

/// Platform note appended to the prompt, so the agent writes local paths the
/// way the machine CrabPort runs on expects — on Windows that means `C:\...`
/// style paths for read_file / read_directory and the local side of the SFTP
/// transfers. Conditionally compiled: the note exists only when it is true.
#[cfg(windows)]
const PLATFORM_NOTE: &str = "\n\nNote: CrabPort itself is running on Windows, so \
every *local* path you use — read_file, read_directory, and the local side \
of sftp_download / sftp_upload — must be Windows-style, e.g. C:\\Users\\... . \
Remote paths follow the remote host's operating system.";
#[cfg(not(windows))]
const PLATFORM_NOTE: &str = "\n\nNote: CrabPort itself is running on a Unix-like \
system, so every *local* path you use — read_file, read_directory, and the \
local side of sftp_download / sftp_upload — is POSIX-style, e.g. /home/... . \
Remote paths follow the remote host's operating system.";

/// The pinned system prompt: base rules plus the platform note.
pub fn system_prompt() -> String {
    system_prompt_with_terminals(&[])
}

/// The pinned system prompt enriched with the roster of terminal panes open
/// in the current tab when 2 or more panes are present.
pub fn system_prompt_with_terminals(terminals: &[TerminalDescriptor]) -> String {
    let mut out = format!("{BASE_PROMPT}{PLATFORM_NOTE}");
    if terminals.len() > 1 {
        out.push_str(
            "\n\nTerminals currently open in this window (pass `terminal` with \
             an id or host label to target a specific pane; omit to target the \
             active pane):",
        );
        for term in terminals {
            let mut caps = Vec::new();
            if term.allow_exec_capture {
                caps.push("exec");
            }
            if term.allow_sftp {
                caps.push("sftp");
            }
            if term.allow_tunnels {
                caps.push("tunnels");
            }
            let active_tag = if term.is_active { " | active" } else { "" };
            let cwd_tag = term
                .cwd
                .as_deref()
                .map(|c| format!(" | cwd={c}"))
                .unwrap_or_default();
            let caps_tag = if caps.is_empty() {
                String::new()
            } else {
                format!(" | caps={}", caps.join(","))
            };
            out.push_str(&format!(
                "\n- id={} | {}{}{}{}",
                term.id, term.label, active_tag, cwd_tag, caps_tag
            ));
        }
    }
    out
}
