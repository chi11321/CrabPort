//! Sync snapshot data structures, canonical content hashing, and custom theme
//! directory helpers.
//!
//! Synced scope:
//! - Sessions (`hosts`, `groups`, `proxies`)
//! - Credentials (`credentials`, decrypted inside the E2EE envelope)
//! - Tunnels (`tunnels`)
//! - Snippets (`snippets`)
//! - Themes (custom `{data_dir}/crabport/themes/*.toml` + active `ThemeConfig`)
//! - Per-host command history (`command_history`)
//!
//! Explicitly NOT synced (local-only per machine):
//! - Connection history (`connection_history`)
//! - Local `.key`, S3 credentials, sync passphrase, and `[sync]` config.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::ThemeConfig;
use crate::credential::{
    CredentialEntry, GroupEntry, HostEntry, ProxyKind, SnippetEntry, TunnelEntry,
};

use super::s3::hex_sha256;

/// Current snapshot schema version.
pub const SNAPSHOT_VERSION: u32 = 1;

/// Plaintext proxy entry inside the E2EE sync envelope (re-encrypted with the
/// receiving machine's local `.key` upon import).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncProxy {
    pub id: i64,
    pub name: String,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

/// Per-host command history entry inside the sync snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncCommandEntry {
    pub host_id: i64,
    pub command: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

/// Core synced payload (everything that participates in content hashing).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncPayload {
    #[serde(default)]
    pub groups: Vec<GroupEntry>,
    #[serde(default)]
    pub proxies: Vec<SyncProxy>,
    #[serde(default)]
    pub credentials: Vec<CredentialEntry>,
    #[serde(default)]
    pub hosts: Vec<HostEntry>,
    #[serde(default)]
    pub tunnels: Vec<TunnelEntry>,
    #[serde(default)]
    pub snippets: Vec<SnippetEntry>,
    #[serde(default)]
    pub command_history: Vec<SyncCommandEntry>,
    /// Custom theme TOML files under `{data_dir}/crabport/themes/*.toml`,
    /// keyed by filename (e.g. `"my-theme.toml"`).
    #[serde(default)]
    pub themes: BTreeMap<String, String>,
    /// Active theme configuration from `config.toml` (`[appearance.theme]`).
    #[serde(default)]
    pub active_theme: Option<ThemeConfig>,
}

/// Top-level versioned sync snapshot serialized to JSON before DEFLATE + AEAD.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncSnapshot {
    pub version: u32,
    pub exported_at: i64,
    pub device_id: String,
    pub payload: SyncPayload,
}

/// Human-readable counts shown in the Sync settings UI and conflict dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotSummary {
    pub exported_at: i64,
    pub device_id: String,
    pub hosts: usize,
    pub credentials: usize,
    pub tunnels: usize,
    pub snippets: usize,
    pub themes: usize,
    pub commands: usize,
}

impl SyncSnapshot {
    /// Deterministic SHA-256 hash of `payload` (ignoring volatile `exported_at`
    /// and `device_id`) so unchanged local state produces the exact same hash.
    pub fn content_hash(&self) -> String {
        let bytes = serde_json::to_vec(&self.payload).unwrap_or_default();
        hex_sha256(&bytes)
    }

    pub fn summary(&self) -> SnapshotSummary {
        SnapshotSummary {
            exported_at: self.exported_at,
            device_id: self.device_id.clone(),
            hosts: self.payload.hosts.len(),
            credentials: self
                .payload
                .credentials
                .iter()
                .filter(|c| !c.anonymous)
                .count(),
            tunnels: self.payload.tunnels.len(),
            snippets: self.payload.snippets.len(),
            themes: self.payload.themes.len(),
            commands: self.payload.command_history.len(),
        }
    }

    pub fn is_effectively_empty(&self) -> bool {
        let p = &self.payload;
        p.hosts.is_empty()
            && p.credentials.is_empty()
            && p.tunnels.is_empty()
            && p.snippets.is_empty()
            && p.groups.is_empty()
            && p.proxies.is_empty()
            && p.command_history.is_empty()
            && p.themes.is_empty()
    }
}

/// Read all `*.toml` custom theme files from `themes_dir`.
pub fn read_custom_themes(themes_dir: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(themes_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(text) = fs::read_to_string(&path) {
            out.insert(name.to_string(), text);
        }
    }
    out
}

/// Write synced custom theme files into `themes_dir`. Rejects any filename
/// containing path separators or `..` to prevent directory traversal.
pub fn write_custom_themes(
    themes_dir: &Path,
    themes: &BTreeMap<String, String>,
    replace_existing: bool,
) -> std::io::Result<()> {
    if themes.is_empty() && !replace_existing {
        return Ok(());
    }
    fs::create_dir_all(themes_dir)?;

    if replace_existing {
        if let Ok(entries) = fs::read_dir(themes_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) == Some("toml") {
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        if !themes.contains_key(name) {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
        }
    }

    for (name, content) in themes {
        if !is_safe_theme_filename(name) {
            tracing::warn!("sync: skipping unsafe theme filename {name:?}");
            continue;
        }
        fs::write(themes_dir.join(name), content)?;
    }
    Ok(())
}

fn is_safe_theme_filename(name: &str) -> bool {
    !name.is_empty()
        && name.ends_with(".toml")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.starts_with('.')
}
