//! End-to-end encrypted S3-compatible configuration & data synchronization.
//!
//! Syncs sessions (`hosts`, `groups`, `proxies`), `credentials`, `tunnels`,
//! `snippets`, custom + active `themes`, and per-host `command_history`.
//! Local `connection_history`, `.key`, S3 secrets, and `[sync]` config stay
//! strictly local to each machine.
//!
//! Conflict detection uses both S3 `ETag` (optimistic concurrency via
//! `If-Match`) and canonical snapshot SHA-256 content hashes so unchanged
//! local state never triggers false conflicts.

pub mod envelope;
pub mod merge;
pub mod s3;
pub mod snapshot;

use std::fmt;
use std::path::Path;

use chrono::Utc;
use parking_lot::Mutex;

use crate::config::{self, SyncConfig};
use crate::store::{
    META_LAST_ETAG, META_LAST_HASH, META_LAST_SYNCED_AT, SECRET_S3_ACCESS_SECRET,
    SECRET_SYNC_PASSPHRASE, Store, StoreError, default_data_dir,
};

pub use merge::merge_snapshots;
pub use s3::{RemoteMeta, S3Client, S3Settings};
pub use snapshot::{
    SNAPSHOT_VERSION, SnapshotSummary, SyncCommandEntry, SyncPayload, SyncProxy, SyncSnapshot,
};

/// Errors produced by S3 sync operations.
#[derive(Debug, Clone)]
pub enum SyncError {
    Config(String),
    Auth(String),
    Network(String),
    Crypto(String),
    WrongPassphrase,
    Format(String),
    PreconditionFailed,
    Store(String),
    Io(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Config(msg) => write!(f, "{msg}"),
            SyncError::Auth(msg) => write!(f, "{msg}"),
            SyncError::Network(msg) => write!(f, "{msg}"),
            SyncError::Crypto(msg) => write!(f, "{msg}"),
            SyncError::WrongPassphrase => {
                write!(f, "failed to decrypt remote snapshot (wrong sync passphrase?)")
            }
            SyncError::Format(msg) => write!(f, "{msg}"),
            SyncError::PreconditionFailed => {
                write!(f, "remote snapshot changed concurrently during upload")
            }
            SyncError::Store(msg) => write!(f, "store error: {msg}"),
            SyncError::Io(msg) => write!(f, "IO error: {msg}"),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<StoreError> for SyncError {
    fn from(e: StoreError) -> Self {
        SyncError::Store(e.to_string())
    }
}

/// Strategy chosen by the user when both local and remote snapshots diverged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveStrategy {
    /// Merge both snapshots deterministically (preserves non-conflicting
    /// additions from both sides, resolves edits by newer timestamp, unions
    /// command history and custom themes), apply locally, and upload.
    SmartMerge,
    /// Overwrite local synced data with the remote snapshot (local
    /// `connection_history` is preserved).
    UseRemote,
    /// Force-upload the local snapshot to S3, overwriting the remote object.
    UseLocal,
}

/// Details of a detected sync conflict presented to the user.
#[derive(Debug, Clone)]
pub struct SyncConflict {
    pub local_summary: SnapshotSummary,
    pub remote_summary: SnapshotSummary,
    pub remote_etag: String,
    pub local_snapshot: SyncSnapshot,
    pub remote_snapshot: SyncSnapshot,
}

/// Result of a sync operation.
#[derive(Debug, Clone)]
pub enum SyncOutcome {
    /// Local and remote are already identical.
    UpToDate(SnapshotSummary),
    /// Local changes were uploaded to S3.
    Pushed(SnapshotSummary),
    /// Remote changes were downloaded and applied locally.
    Pulled(SnapshotSummary),
    /// Conflict was resolved via Smart Merge and synced both ways.
    Merged(SnapshotSummary),
    /// Both local and remote changed since the last sync — user decision
    /// required via [`resolve_conflict`].
    Conflict(Box<SyncConflict>),
}

/// Local sync metadata shown in the Settings UI.
#[derive(Debug, Clone, Default)]
pub struct LocalSyncStatus {
    pub last_synced_at: Option<i64>,
    pub last_etag: Option<String>,
    pub has_secret_key: bool,
    pub has_passphrase: bool,
}

/// Read local sync status & secret presence indicators from `store`.
pub fn local_status(store: &Store) -> LocalSyncStatus {
    let last_synced_at = store
        .sync_meta(META_LAST_SYNCED_AT)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok());
    let last_etag = store
        .sync_meta(META_LAST_ETAG)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty());
    let has_secret_key = store
        .sync_secret(SECRET_S3_ACCESS_SECRET)
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty());
    let has_passphrase = store
        .sync_secret(SECRET_SYNC_PASSPHRASE)
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty());
    LocalSyncStatus {
        last_synced_at,
        last_etag,
        has_secret_key,
        has_passphrase,
    }
}

fn build_client(cfg: &SyncConfig, store: &Store) -> Result<(S3Client, String), SyncError> {
    let secret_key = store
        .sync_secret(SECRET_S3_ACCESS_SECRET)?
        .unwrap_or_default();
    let passphrase = store
        .sync_secret(SECRET_SYNC_PASSPHRASE)?
        .unwrap_or_default();
    let settings = S3Settings {
        endpoint: cfg.endpoint.clone(),
        region: cfg.region.clone(),
        bucket: cfg.bucket.clone(),
        object_key: cfg.object_key.clone(),
        access_key_id: cfg.access_key_id.clone(),
        secret_access_key: secret_key,
        path_style: cfg.path_style,
    };
    let client = S3Client::new(settings)?;
    Ok((client, passphrase))
}

fn themes_dir_for_data(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("themes")
}

/// Export the current machine's synced data into a [`SyncSnapshot`].
pub fn build_local_snapshot(store: &Store, data_dir: &Path) -> Result<SyncSnapshot, SyncError> {
    let mut payload = store.export_sync_payload()?;
    payload.themes = snapshot::read_custom_themes(&themes_dir_for_data(data_dir));
    payload.active_theme = Some(config::with(|c| c.appearance.theme.clone()));
    let device_id = store.sync_device_id()?;
    Ok(SyncSnapshot {
        version: SNAPSHOT_VERSION,
        exported_at: Utc::now().timestamp(),
        device_id,
        payload,
    })
}

/// Apply `snap` to `store`, custom themes directory, and active theme config.
/// Never touches `connection_history` or `[sync]` config.
pub fn apply_snapshot_locally(
    store: &Store,
    data_dir: &Path,
    snap: &SyncSnapshot,
    replace_themes: bool,
) -> Result<(), SyncError> {
    store.apply_sync_payload(&snap.payload)?;
    snapshot::write_custom_themes(
        &themes_dir_for_data(data_dir),
        &snap.payload.themes,
        replace_themes,
    )
    .map_err(|e| SyncError::Io(format!("failed to write custom themes: {e}")))?;

    if let Some(ref theme) = snap.payload.active_theme {
        let theme = theme.clone();
        config::update(|cfg| {
            cfg.appearance.theme = theme;
        })
        .map_err(|e| SyncError::Io(e.to_string()))?;
    }
    Ok(())
}

fn record_sync_success(store: &Store, etag: &str, content_hash: &str) -> Result<(), SyncError> {
    let now = Utc::now().timestamp().to_string();
    store.set_sync_meta(META_LAST_ETAG, etag)?;
    store.set_sync_meta(META_LAST_HASH, content_hash)?;
    store.set_sync_meta(META_LAST_SYNCED_AT, &now)?;
    Ok(())
}

fn seal_snapshot(snap: &SyncSnapshot, passphrase: &str) -> Result<Vec<u8>, SyncError> {
    let json = serde_json::to_vec(snap)
        .map_err(|e| SyncError::Format(format!("serialize snapshot failed: {e}")))?;
    envelope::seal(&json, passphrase)
}

fn open_snapshot(blob: &[u8], passphrase: &str) -> Result<SyncSnapshot, SyncError> {
    let json = envelope::open(blob, passphrase)?;
    let snap: SyncSnapshot = serde_json::from_slice(&json)
        .map_err(|e| SyncError::Format(format!("parse remote snapshot failed: {e}")))?;
    if snap.version > SNAPSHOT_VERSION {
        return Err(SyncError::Format(format!(
            "remote snapshot version {} is newer than this version of CrabPort (supported: {})",
            snap.version, SNAPSHOT_VERSION
        )));
    }
    Ok(snap)
}

/// Test S3 endpoint reachability and credentials.
///
/// Acquires `store` only briefly to read the secret key; the lock is released
/// before any network I/O so the UI thread never blocks.
pub fn test_connection(
    cfg: &SyncConfig,
    store: &Mutex<Store>,
) -> Result<Option<RemoteMeta>, SyncError> {
    let (client, _) = {
        let s = store.lock();
        build_client(cfg, &s)?
    };
    client.test_connection()
}

/// Run smart bidirectional sync with automatic conflict detection.
///
/// Acquires `store` only for brief local SQLite reads/writes and drops the
/// lock before all network I/O and PBKDF2/AES operations.
pub fn sync_now(cfg: &SyncConfig, store: &Mutex<Store>) -> Result<SyncOutcome, SyncError> {
    let data_dir = default_data_dir()?;
    let (client, passphrase, local_snap, last_etag, last_hash) = {
        let s = store.lock();
        let (client, passphrase) = build_client(cfg, &s)?;
        if passphrase.is_empty() {
            return Err(SyncError::Config("sync passphrase is required".into()));
        }
        let local_snap = build_local_snapshot(&s, &data_dir)?;
        let last_etag = s.sync_meta(META_LAST_ETAG)?.filter(|v| !v.is_empty());
        let last_hash = s.sync_meta(META_LAST_HASH)?.filter(|v| !v.is_empty());
        (client, passphrase, local_snap, last_etag, last_hash)
    };

    let local_hash = local_snap.content_hash();
    let remote_meta = client.head()?;

    // Case 1: No remote snapshot yet -> upload local snapshot.
    let Some(meta) = remote_meta else {
        let sealed = seal_snapshot(&local_snap, &passphrase)?;
        let new_etag = client.put(&sealed, None)?;
        record_sync_success(&store.lock(), &new_etag, &local_hash)?;
        return Ok(SyncOutcome::Pushed(local_snap.summary()));
    };

    let local_changed = last_hash.as_deref() != Some(local_hash.as_str());
    let remote_changed = last_etag.as_deref() != Some(meta.etag.as_str());

    // Case 2: Neither side changed.
    if !local_changed && !remote_changed {
        return Ok(SyncOutcome::UpToDate(local_snap.summary()));
    }

    // Case 3: Only local changed -> conditional PUT with `If-Match`.
    if local_changed && !remote_changed {
        let sealed = seal_snapshot(&local_snap, &passphrase)?;
        match client.put(&sealed, last_etag.as_deref()) {
            Ok(new_etag) => {
                record_sync_success(&store.lock(), &new_etag, &local_hash)?;
                return Ok(SyncOutcome::Pushed(local_snap.summary()));
            }
            Err(SyncError::PreconditionFailed) => {
                // Another device uploaded between HEAD and PUT -> fall through
                // to download remote and surface conflict cleanly.
            }
            Err(e) => return Err(e),
        }
    }

    // Download & decrypt remote snapshot for Case 4 (pull) or Case 5 (conflict).
    let Some((remote_blob, remote_etag)) = client.get()? else {
        let sealed = seal_snapshot(&local_snap, &passphrase)?;
        let new_etag = client.put(&sealed, None)?;
        record_sync_success(&store.lock(), &new_etag, &local_hash)?;
        return Ok(SyncOutcome::Pushed(local_snap.summary()));
    };
    let remote_snap = open_snapshot(&remote_blob, &passphrase)?;
    let remote_hash = remote_snap.content_hash();

    // If decrypted payloads are actually identical, fast-forward metadata!
    if remote_hash == local_hash {
        record_sync_success(&store.lock(), &remote_etag, &local_hash)?;
        return Ok(SyncOutcome::UpToDate(local_snap.summary()));
    }

    // Case 4: Only remote changed, OR first sync on a fresh/empty local device.
    if !local_changed || (last_etag.is_none() && local_snap.is_effectively_empty()) {
        {
            let s = store.lock();
            apply_snapshot_locally(&s, &data_dir, &remote_snap, true)?;
            let new_local_hash = build_local_snapshot(&s, &data_dir)?.content_hash();
            record_sync_success(&s, &remote_etag, &new_local_hash)?;
        }
        return Ok(SyncOutcome::Pulled(remote_snap.summary()));
    }

    // Case 5: Both local and remote have independent changes -> Conflict!
    Ok(SyncOutcome::Conflict(Box::new(SyncConflict {
        local_summary: local_snap.summary(),
        remote_summary: remote_snap.summary(),
        remote_etag,
        local_snapshot: local_snap,
        remote_snapshot: remote_snap,
    })))
}

/// Unconditionally upload the local snapshot to S3 (overwriting remote).
pub fn force_push(cfg: &SyncConfig, store: &Mutex<Store>) -> Result<SyncOutcome, SyncError> {
    let data_dir = default_data_dir()?;
    let (client, passphrase, local_snap) = {
        let s = store.lock();
        let (client, passphrase) = build_client(cfg, &s)?;
        let local_snap = build_local_snapshot(&s, &data_dir)?;
        (client, passphrase, local_snap)
    };
    let local_hash = local_snap.content_hash();
    let sealed = seal_snapshot(&local_snap, &passphrase)?;
    let new_etag = client.put(&sealed, None)?;
    record_sync_success(&store.lock(), &new_etag, &local_hash)?;
    Ok(SyncOutcome::Pushed(local_snap.summary()))
}

/// Unconditionally download the remote snapshot and replace synced local data
/// (local `connection_history` is preserved).
pub fn force_pull(cfg: &SyncConfig, store: &Mutex<Store>) -> Result<SyncOutcome, SyncError> {
    let data_dir = default_data_dir()?;
    let (client, passphrase) = {
        let s = store.lock();
        build_client(cfg, &s)?
    };
    let Some((blob, remote_etag)) = client.get()? else {
        return Err(SyncError::Format("no remote snapshot found on S3".into()));
    };
    let remote_snap = open_snapshot(&blob, &passphrase)?;
    {
        let s = store.lock();
        apply_snapshot_locally(&s, &data_dir, &remote_snap, true)?;
        let new_local_hash = build_local_snapshot(&s, &data_dir)?.content_hash();
        record_sync_success(&s, &remote_etag, &new_local_hash)?;
    }
    Ok(SyncOutcome::Pulled(remote_snap.summary()))
}

/// Resolve a previously detected [`SyncConflict`] using the user's chosen
/// [`ResolveStrategy`].
pub fn resolve_conflict(
    cfg: &SyncConfig,
    store: &Mutex<Store>,
    conflict: &SyncConflict,
    strategy: ResolveStrategy,
) -> Result<SyncOutcome, SyncError> {
    let data_dir = default_data_dir()?;
    let (client, passphrase, device_id) = {
        let s = store.lock();
        let (client, passphrase) = build_client(cfg, &s)?;
        let device_id = s.sync_device_id()?;
        (client, passphrase, device_id)
    };

    match strategy {
        ResolveStrategy::UseRemote => {
            {
                let s = store.lock();
                apply_snapshot_locally(&s, &data_dir, &conflict.remote_snapshot, true)?;
                let new_hash = build_local_snapshot(&s, &data_dir)?.content_hash();
                record_sync_success(&s, &conflict.remote_etag, &new_hash)?;
            }
            Ok(SyncOutcome::Pulled(conflict.remote_summary.clone()))
        }
        ResolveStrategy::UseLocal => {
            let local_hash = conflict.local_snapshot.content_hash();
            let sealed = seal_snapshot(&conflict.local_snapshot, &passphrase)?;
            let new_etag = client.put(&sealed, None)?;
            record_sync_success(&store.lock(), &new_etag, &local_hash)?;
            Ok(SyncOutcome::Pushed(conflict.local_summary.clone()))
        }
        ResolveStrategy::SmartMerge => {
            let merged = merge_snapshots(
                &conflict.local_snapshot,
                &conflict.remote_snapshot,
                device_id,
                Utc::now().timestamp(),
            );
            let sealed = seal_snapshot(&merged, &passphrase)?;
            let new_etag = client.put(&sealed, Some(&conflict.remote_etag))?;
            {
                let s = store.lock();
                apply_snapshot_locally(&s, &data_dir, &merged, false)?;
                let new_hash = build_local_snapshot(&s, &data_dir)?.content_hash();
                record_sync_success(&s, &new_etag, &new_hash)?;
            }
            Ok(SyncOutcome::Merged(merged.summary()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::{
        CredentialEntry, CredentialKind, GroupKind, HostEntry, HostKind, PrivateKeyKind,
        ProxyEntry, ProxyKind, TunnelEntry, TunnelKind,
    };
    use crate::store::{ConnectionEvent, ConnectionStatus};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crabport-sync-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn snapshot_reencrypts_across_devices_and_preserves_local_connection_history() {
        let dir_a = temp_dir("dev-a");
        let dir_b = temp_dir("dev-b");

        let store_a = Store::open_at(dir_a.clone()).unwrap();
        let gid = store_a.add_group("Prod", GroupKind::Host, None).unwrap();
        let pid = store_a
            .add_proxy(&ProxyEntry {
                id: 0,
                name: "local-socks".into(),
                kind: ProxyKind::Socks5,
                host: "127.0.0.1".into(),
                port: 1080,
                username: None,
                password: None,
                created_at: 0,
            })
            .unwrap();
        let cid = store_a
            .add_credential(&CredentialEntry {
                id: 0,
                name: "prod-pw".into(),
                kind: CredentialKind::Password,
                anonymous: false,
                secret: "top-secret-password".into(),
                private_key: String::new(),
                private_key_kind: PrivateKeyKind::Content,
                public_key: String::new(),
                certificate: String::new(),
            })
            .unwrap();
        let hid = store_a
            .add_host(&HostEntry {
                id: 0,
                name: "web-01".into(),
                host: "10.0.0.10".into(),
                port: 22,
                username: "ubuntu".into(),
                credential_id: Some(cid),
                kind: HostKind::Ssh,
                last_login: Some(12345),
                favorite: true,
                proxy_id: Some(pid),
                group_id: Some(gid),
                startup_command: "tmux attach".into(),
                serial_baud_rate: None,
                serial_data_bits: None,
                serial_parity: None,
                serial_stop_bits: None,
                serial_flow_control: None,
                jump_host_id: None,
                os_id: None,
            })
            .unwrap();
        store_a
            .add_tunnel(&TunnelEntry {
                id: 0,
                name: "db-fwd".into(),
                host_id: hid,
                kind: TunnelKind::Local,
                bind_addr: "127.0.0.1".into(),
                bind_port: 5432,
                target_host: "127.0.0.1".into(),
                target_port: 5432,
                created_at: 100,
                favorite: false,
                group_id: None,
            })
            .unwrap();
        store_a
            .add_snippet("tail logs", "tail -f /var/log/syslog", true, None)
            .unwrap();
        store_a.add_command(hid, "systemctl status nginx").unwrap();
        // Local connection history on Device A (should NOT be exported)
        store_a
            .add_connection_event(&ConnectionEvent {
                id: 0,
                name: "device-a-event".into(),
                kind: HostKind::Ssh,
                address: "10.0.0.10".into(),
                port: 22,
                username: "ubuntu".into(),
                status: ConnectionStatus::Success,
                error: None,
                created_at: 999,
            })
            .unwrap();

        // Export + E2EE seal on Device A
        let snap_a = build_local_snapshot(&store_a, &dir_a).unwrap();
        let sealed = seal_snapshot(&snap_a, "my-sync-pass").unwrap();

        // Device B has its own independent `.key` and its own local connection history
        let store_b = Store::open_at(dir_b.clone()).unwrap();
        store_b
            .add_connection_event(&ConnectionEvent {
                id: 0,
                name: "device-b-local-only".into(),
                kind: HostKind::Ssh,
                address: "192.168.1.5".into(),
                port: 22,
                username: "root".into(),
                status: ConnectionStatus::Success,
                error: None,
                created_at: 888,
            })
            .unwrap();

        // Decrypt + apply on Device B
        let opened = open_snapshot(&sealed, "my-sync-pass").unwrap();
        store_b.apply_sync_payload(&opened.payload).unwrap();

        // Verify synced data arrived intact & credentials re-encrypted with B's key
        let hosts_b = store_b.hosts().unwrap();
        assert_eq!(hosts_b.len(), 1);
        assert_eq!(hosts_b[0].name, "web-01");
        assert_eq!(hosts_b[0].os_id, None);
        let proxies_b = store_b.proxies().unwrap();
        assert_eq!(proxies_b.len(), 1);
        assert_eq!(proxies_b[0].username, None);
        assert_eq!(
            store_b.resolve_secret(&hosts_b[0]).unwrap().as_deref(),
            Some("top-secret-password")
        );
        assert_eq!(store_b.tunnels().unwrap().len(), 1);
        assert_eq!(store_b.snippets().unwrap().len(), 1);
        assert_eq!(
            store_b.commands_for_host(hosts_b[0].id).unwrap(),
            vec!["systemctl status nginx"]
        );

        // Verify Device B's local connection history was NOT overwritten or polluted by Device A
        let events_b = store_b.connection_history().unwrap();
        assert_eq!(events_b.len(), 1);
        assert_eq!(events_b[0].name, "device-b-local-only");

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
