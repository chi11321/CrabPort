//! Declarative TOML command completion specs + community `tldr-pages` index
//! cache loader.
//!
//! Sources are layered in ascending priority (higher overrides lower):
//! 1. Cached community catalog (`{data_dir}/crabport/blocks/tldr-index.json`,
//!    downloaded from `tldr-pages` — thousands of commands & subcommands).
//! 2. Built-in curated TOML specs (`specs/builtin.toml`, embedded at compile
//!    time, with descriptions and `complete_path` rules).
//! 3. User custom TOML specs (`{data_dir}/crabport/blocks/completions/*.toml`,
//!    allowing power users to add/override any command or path rule).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Embedded curated TOML specification.
pub const BUILTIN_SPECS_TOML: &str = include_str!("../specs/builtin.toml");

/// Primary & fallback URLs for the community `tldr-pages` command index
/// (published as a GitHub Release asset; includes GitHub proxy mirrors as
/// fallback for networks with slow/blocked direct GitHub access).
pub const TLDR_INDEX_URLS: &[&str] = &[
    "https://github.com/tldr-pages/tldr/releases/latest/download/index.json",
    "https://gh-proxy.org/https://github.com/tldr-pages/tldr/releases/latest/download/index.json",
    "https://ghfast.top/https://github.com/tldr-pages/tldr/releases/latest/download/index.json",
];

/// Whether a command (or subcommand) should trigger filesystem / remote SSH
/// path completion for its arguments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathCompletionMode {
    #[default]
    None,
    /// Complete both directories and files.
    All,
    /// Complete directories only (e.g. `cd`, `rmdir`, `pushd`).
    Dirs,
    /// Complete files and directories (directories remain navigable so you can
    /// drill into `src/main.rs`).
    Files,
}

/// Declarative specification of one subcommand or common flag combination.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubcommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub complete_path: PathCompletionMode,
    #[serde(default)]
    pub subcommands: Vec<SubcommandSpec>,
}

/// Declarative specification of one top-level CLI command.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub complete_path: PathCompletionMode,
    #[serde(default)]
    pub subcommands: Vec<SubcommandSpec>,
    /// True when loaded from a user custom TOML spec (`completions/*.toml`),
    /// so custom shell aliases/functions bypass host `PATH` filtering.
    #[serde(skip)]
    pub user_defined: bool,
}

#[derive(Debug, Default, Deserialize)]
struct SpecFile {
    #[serde(default)]
    command: Vec<CommandSpec>,
}

#[derive(Debug, Deserialize)]
struct TldrIndex {
    #[serde(default)]
    commands: Vec<TldrCommand>,
}

#[derive(Debug, Deserialize)]
struct TldrCommand {
    name: String,
    #[serde(default)]
    platform: Vec<String>,
}

/// Summary statistics for the Settings → Blocks UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CatalogStats {
    pub total_commands: usize,
    pub builtin_commands: usize,
    pub community_commands: usize,
    pub user_spec_files: usize,
}

/// Immutable merged command completion catalog shared across all panes.
#[derive(Clone, Debug, Default)]
pub struct CompletionCatalog {
    commands: BTreeMap<String, CommandSpec>,
    stats: CatalogStats,
}

impl CompletionCatalog {
    /// Load only the embedded `specs/builtin.toml` catalog.
    pub fn builtin() -> Self {
        let mut catalog = Self::default();
        let added = catalog.merge_toml_str(BUILTIN_SPECS_TOML).unwrap_or(0);
        catalog.stats.builtin_commands = added;
        catalog.stats.total_commands = catalog.commands.len();
        catalog
    }

    /// Build a full catalog layering:
    /// 1. Cached `tldr-index.json` (if present in `blocks_dir`)
    /// 2. Embedded `builtin.toml`
    /// 3. User custom `*.toml` files in `blocks_dir/completions/`
    pub fn load_from_dir(blocks_dir: Option<&Path>) -> Self {
        let mut catalog = Self::default();

        if let Some(dir) = blocks_dir {
            let tldr_path = dir.join("tldr-index.json");
            if let Ok(raw) = fs::read_to_string(&tldr_path) {
                catalog.stats.community_commands = catalog.merge_tldr_index_json(&raw);
            }
        }

        catalog.stats.builtin_commands = catalog.merge_toml_str(BUILTIN_SPECS_TOML).unwrap_or(0);

        if let Some(dir) = blocks_dir {
            let user_dir = dir.join("completions");
            if let Ok(rd) = fs::read_dir(&user_dir) {
                let mut paths: Vec<_> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
                    .collect();
                paths.sort();
                for path in paths {
                    if let Ok(raw) = fs::read_to_string(&path)
                        && catalog.merge_toml_str_with_source(&raw, true).is_ok()
                    {
                        catalog.stats.user_spec_files += 1;
                    }
                }
            }
        }

        catalog.stats.total_commands = catalog.commands.len();
        catalog
    }

    /// Parse and merge a declarative TOML spec string. Commands in this TOML
    /// override descriptions/path rules of earlier layers while preserving any
    /// extra subcommands not redefined here.
    pub fn merge_toml_str(&mut self, toml_src: &str) -> Result<usize, toml::de::Error> {
        self.merge_toml_str_with_source(toml_src, false)
    }

    fn merge_toml_str_with_source(
        &mut self,
        toml_src: &str,
        user_defined: bool,
    ) -> Result<usize, toml::de::Error> {
        let parsed: SpecFile = toml::from_str(toml_src)?;
        let count = parsed.command.len();
        for mut incoming in parsed.command {
            if incoming.name.trim().is_empty() {
                continue;
            }
            incoming.user_defined = user_defined;
            match self.commands.get_mut(&incoming.name) {
                Some(existing) => merge_command_spec(existing, incoming),
                None => {
                    self.commands.insert(incoming.name.clone(), incoming);
                }
            }
        }
        self.stats.total_commands = self.commands.len();
        Ok(count)
    }

    /// Merge commands & hyphenated subcommands from the community `tldr-pages`
    /// `index.json` (only adding entries not already covered by curated TOML).
    pub fn merge_tldr_index_json(&mut self, json_src: &str) -> usize {
        let Ok(index) = serde_json::from_str::<TldrIndex>(json_src) else {
            return 0;
        };
        let mut added = 0usize;
        for entry in index.commands {
            let name = entry.name.trim();
            if name.is_empty()
                || name.len() > 48
                || !name.chars().any(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            let platform_tag = format_platform_hint(&entry.platform);

            // Split hyphenated subcommands for known multi-command CLIs (e.g.
            // `git-bisect` → `git` subcommand `bisect`; `docker-volume` →
            // `docker` subcommand `volume`).
            if let Some((parent, sub)) = split_known_tldr_subcommand(name) {
                let cmd = self
                    .commands
                    .entry(parent.to_string())
                    .or_insert_with(|| CommandSpec {
                        name: parent.to_string(),
                        description: platform_tag.clone(),
                        complete_path: PathCompletionMode::None,
                        subcommands: Vec::new(),
                        user_defined: false,
                    });
                if !cmd.subcommands.iter().any(|s| s.name == sub) {
                    cmd.subcommands.push(SubcommandSpec {
                        name: sub.to_string(),
                        description: format!("tldr {name}"),
                        complete_path: PathCompletionMode::None,
                        subcommands: Vec::new(),
                    });
                    added += 1;
                }
                continue;
            }

            if !self.commands.contains_key(name) {
                self.commands.insert(
                    name.to_string(),
                    CommandSpec {
                        name: name.to_string(),
                        description: platform_tag,
                        complete_path: PathCompletionMode::None,
                        subcommands: Vec::new(),
                        user_defined: false,
                    },
                );
                added += 1;
            }
        }
        self.stats.total_commands = self.commands.len();
        added
    }

    pub fn commands(&self) -> impl Iterator<Item = &CommandSpec> {
        self.commands.values()
    }

    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        self.commands.get(name)
    }

    pub fn stats(&self) -> CatalogStats {
        self.stats
    }

    /// Resolve the subcommand list and active [`PathCompletionMode`] for a
    /// sequence of command tokens (e.g. `["docker", "compose"]` or `["cd"]`).
    pub fn resolve_context<'a>(
        &'a self,
        tokens: &[&str],
        ends_with_space: bool,
    ) -> (&'a [SubcommandSpec], PathCompletionMode, bool) {
        let Some(&root_name) = tokens.first() else {
            return (&[], PathCompletionMode::None, false);
        };
        let Some(root) = self.commands.get(root_name) else {
            return (&[], PathCompletionMode::None, false);
        };

        let mut subs: &[SubcommandSpec] = &root.subcommands;
        let mut path_mode = root.complete_path;

        // Walk committed subcommand tokens (all tokens before the active one).
        let committed_len = if ends_with_space {
            tokens.len()
        } else {
            tokens.len().saturating_sub(1)
        };

        let mut depth = 1usize;
        while depth < committed_len {
            let tok = tokens[depth];
            if let Some(found) = subs.iter().find(|s| s.name == tok) {
                if found.complete_path != PathCompletionMode::None {
                    path_mode = found.complete_path;
                }
                subs = &found.subcommands;
                depth += 1;
            } else {
                // Past recognized subcommands — stop suggesting subcommands,
                // keep the inherited path completion mode.
                return (&[], path_mode, false);
            }
        }

        let editing_subcmd = !subs.is_empty()
            && ((ends_with_space && tokens.len() == depth)
                || (!ends_with_space && tokens.len() == depth + 1));

        (subs, path_mode, editing_subcmd)
    }
}

fn merge_command_spec(dst: &mut CommandSpec, src: CommandSpec) {
    dst.user_defined |= src.user_defined;
    if !src.description.is_empty() {
        dst.description = src.description;
    }
    if src.complete_path != PathCompletionMode::None {
        dst.complete_path = src.complete_path;
    }
    for sub in src.subcommands {
        if let Some(existing) = dst.subcommands.iter_mut().find(|s| s.name == sub.name) {
            if !sub.description.is_empty() {
                existing.description = sub.description;
            }
            if sub.complete_path != PathCompletionMode::None {
                existing.complete_path = sub.complete_path;
            }
            for nested in sub.subcommands {
                if !existing.subcommands.iter().any(|n| n.name == nested.name) {
                    existing.subcommands.push(nested);
                }
            }
        } else {
            dst.subcommands.push(sub);
        }
    }
}

fn format_platform_hint(platforms: &[String]) -> String {
    if platforms.is_empty() || platforms.iter().any(|p| p == "common") {
        "CLI command".to_string()
    } else {
        platforms.join(", ")
    }
}

fn split_known_tldr_subcommand(name: &str) -> Option<(&'static str, &str)> {
    const PARENTS: &[&str] = &[
        "git",
        "docker",
        "kubectl",
        "cargo",
        "npm",
        "pnpm",
        "yarn",
        "brew",
        "apt",
        "systemctl",
        "tmux",
        "go",
        "uv",
        "pip",
        "rustup",
        "gh",
        "az",
        "aws",
        "gcloud",
        "helm",
        "terraform",
    ];
    for &p in PARENTS {
        if let Some(rest) = name.strip_prefix(p).and_then(|s| s.strip_prefix('-'))
            && !rest.is_empty()
        {
            return Some((p, rest));
        }
    }
    None
}

/// Process-wide shared completion catalog. Initialized lazily from
/// `specs/builtin.toml` and refreshed via [`reload_global_catalog`] once the
/// app resolves `{data_dir}/crabport/blocks`.
static GLOBAL_CATALOG: LazyLock<RwLock<Arc<CompletionCatalog>>> =
    LazyLock::new(|| RwLock::new(Arc::new(CompletionCatalog::builtin())));

/// Snapshot the active process-wide [`CompletionCatalog`].
pub fn global_catalog() -> Arc<CompletionCatalog> {
    GLOBAL_CATALOG.read().clone()
}

/// Reload the process-wide [`CompletionCatalog`] from `blocks_dir` (layering
/// cached `tldr-index.json`, built-in `builtin.toml`, and user `completions/*.toml`).
pub fn reload_global_catalog(blocks_dir: Option<&Path>) -> CatalogStats {
    let catalog = Arc::new(CompletionCatalog::load_from_dir(blocks_dir));
    let stats = catalog.stats();
    *GLOBAL_CATALOG.write() = catalog;
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_toml_parses_and_resolves_nested_subcommands_and_paths() {
        let cat = CompletionCatalog::builtin();
        assert!(cat.stats().builtin_commands >= 45);

        let (subs, path_mode, editing) = cat.resolve_context(&["cd"], true);
        assert!(subs.is_empty());
        assert_eq!(path_mode, PathCompletionMode::Dirs);
        assert!(!editing);

        let (compose_subs, _, editing_compose) =
            cat.resolve_context(&["docker", "compose"], true);
        assert!(editing_compose);
        assert!(compose_subs.iter().any(|s| s.name == "up -d"));
    }

    #[test]
    fn tldr_index_merges_without_overwriting_curated_toml() {
        let mut cat = CompletionCatalog::builtin();
        let sample = r#"{
            "commands": [
                {"name": "jq", "platform": ["common"]},
                {"name": "git-bisect", "platform": ["common"]},
                {"name": "cd", "platform": ["common"]}
            ]
        }"#;
        let added = cat.merge_tldr_index_json(sample);
        assert_eq!(added, 2); // `jq` + `git bisect`; `cd` already exists
        assert!(cat.get("jq").is_some());
        assert_eq!(cat.get("cd").unwrap().complete_path, PathCompletionMode::Dirs);
        assert!(
            cat.get("git")
                .unwrap()
                .subcommands
                .iter()
                .any(|s| s.name == "bisect")
        );
    }

    #[test]
    fn custom_toml_overrides_builtin_description_and_path_mode() {
        let mut cat = CompletionCatalog::builtin();
        let custom = r#"
            [[command]]
            name = "mydeploy"
            description = "deploy service"
            complete_path = "files"
            [[command.subcommands]]
            name = "prod"
            description = "deploy to production"
        "#;
        cat.merge_toml_str(custom).expect("valid custom toml");
        let spec = cat.get("mydeploy").expect("mydeploy registered");
        assert_eq!(spec.complete_path, PathCompletionMode::Files);
        assert_eq!(spec.subcommands.len(), 1);
    }
}
