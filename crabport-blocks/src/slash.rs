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
        assert_eq!(parse_slash_command("ls /agent"), None);
    }
}
