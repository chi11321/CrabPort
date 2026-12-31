//! Slash-command parsing and registry for Blocks mode (e.g. `/agent <prompt>`).
//!
//! Keeps command recognition pure-Rust and GPUI-free so both the completion
//! engine and the UI composer share a single source of truth, while allowing
//! future agent/tool integrations to plug into [`BlockSlashCommand`] cleanly.

/// Recognized slash command submitted from the Blocks composer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockSlashCommand {
    /// Invoke the AI agent directly from the Blocks composer with an optional
    /// natural-language instruction.
    Agent { prompt: String },
}

/// Static descriptor for a built-in Blocks slash command (drives completion).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub takes_args: bool,
}

/// Built-in Blocks slash commands offered in completion when typing `/...`.
pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[SlashCommandSpec {
    name: "/agent",
    description: "Invoke AI Agent in Blocks mode",
    takes_args: true,
}];

/// Strip a leading `/agent` followed immediately by whitespace (`' '`, `'\t'`,
/// `'\n'`, `'\r'`), returning the trailing text after that whitespace.
///
/// Requires a full-token match + trailing whitespace so typing bare `/agent`
/// (before pressing Space) or extended tokens like `/agent1` or `/agent/run.sh`
/// never prematurely trigger Agent mode.
pub fn strip_agent_trigger(raw: &str) -> Option<&str> {
    let rest = raw.trim_start().strip_prefix("/agent")?;
    let first = rest.chars().next()?;
    if first.is_whitespace() {
        Some(&rest[first.len_utf8()..])
    } else {
        None
    }
}

/// Parse `raw` composer input into a [`BlockSlashCommand`] if it starts with a
/// registered slash command.
///
/// Ordinary Unix absolute paths (e.g. `/usr/bin/env`, `/agent/run.sh`) are
/// never matched so shell execution is unaffected.
pub fn parse_slash_command(raw: &str) -> Option<BlockSlashCommand> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (head, rest) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
        None => (trimmed, ""),
    };
    match head {
        "/agent" => Some(BlockSlashCommand::Agent {
            prompt: rest.to_string(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agent_slash_command_with_and_without_prompt() {
        assert_eq!(
            parse_slash_command("/agent"),
            Some(BlockSlashCommand::Agent {
                prompt: String::new()
            })
        );
        assert_eq!(
            parse_slash_command("  /agent   check disk usage  "),
            Some(BlockSlashCommand::Agent {
                prompt: "check disk usage".to_string()
            })
        );
    }

    #[test]
    fn ignores_ordinary_unix_absolute_paths() {
        assert_eq!(parse_slash_command("/usr/bin/env"), None);
        assert_eq!(parse_slash_command("/agent/run.sh"), None);
        assert_eq!(parse_slash_command("/agent1"), None);
        assert_eq!(parse_slash_command("/agent1 ls"), None);
        assert_eq!(parse_slash_command("ls /agent"), None);
    }

    #[test]
    fn strip_agent_trigger_requires_exact_token_and_whitespace() {
        assert_eq!(strip_agent_trigger("/agent "), Some(""));
        assert_eq!(strip_agent_trigger("  /agent check disk"), Some("check disk"));
        assert_eq!(strip_agent_trigger("/agent\tstatus"), Some("status"));
        assert_eq!(strip_agent_trigger("/agent\nhello"), Some("hello"));
        assert_eq!(strip_agent_trigger("/agent"), None);
        assert_eq!(strip_agent_trigger("/agent1"), None);
        assert_eq!(strip_agent_trigger("/agent1 ls"), None);
        assert_eq!(strip_agent_trigger("/agent/run.sh"), None);
        assert_eq!(strip_agent_trigger("echo /agent "), None);
    }
}
