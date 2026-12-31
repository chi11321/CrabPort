//! Store-side support for S3 configuration sync:
//! - Encrypted local storage for S3 secret access key & E2EE sync passphrase
//!   (`sync_secrets`, never exported).
//! - Local sync metadata (`sync_meta`: `last_etag`, `last_synced_hash`,
//!   `last_synced_at`, `device_id`, never exported).
//! - Atomic export & import of synced tables (`groups`, `proxies`,
//!   `credentials`, `hosts`, `tunnels`, `snippets`, `command_history`).
//!   `connection_history` is intentionally untouched so it remains local per
//!   machine.

use rusqlite::{OptionalExtension, params};

use crate::credential::{CredentialKind, GroupKind, HostKind, PrivateKeyKind, ProxyKind};
use crate::crypto;
use crate::store::StoreError;
use crate::sync::snapshot::{SyncCommandEntry, SyncPayload, SyncProxy};

use super::Store;

/// Secret keys stored encrypted in `sync_secrets`.
pub const SECRET_S3_ACCESS_SECRET: &str = "s3_secret_key";
pub const SECRET_SYNC_PASSPHRASE: &str = "sync_passphrase";

/// Metadata keys stored in `sync_meta`.
pub const META_LAST_ETAG: &str = "last_etag";
pub const META_LAST_HASH: &str = "last_synced_hash";
pub const META_LAST_SYNCED_AT: &str = "last_synced_at";
pub const META_DEVICE_ID: &str = "device_id";

impl Store {
    // -------------------------------------------------------------------
    // Encrypted sync secrets
    // -------------------------------------------------------------------

    pub fn sync_secret(&self, key: &str) -> Result<Option<String>, StoreError> {
        let blob: Option<Vec<u8>> = self
            .db
            .query_row(
                "SELECT value FROM sync_secrets WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| StoreError::Db(e.to_string()))?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        if blob.is_empty() {
            return Ok(Some(String::new()));
        }
        let plain = crypto::decrypt(&blob, &self.enc_key)?;
        String::from_utf8(plain)
            .map(Some)
            .map_err(|e| StoreError::Crypto(e.to_string()))
    }

    pub fn set_sync_secret(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let blob = self.encrypt_field(value)?;
        self.db
            .execute(
                "INSERT INTO sync_secrets (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, blob],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        Ok(())
    }

    // -------------------------------------------------------------------
    // Local sync metadata
    // -------------------------------------------------------------------

    pub fn sync_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        self.db
            .query_row(
                "SELECT value FROM sync_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| StoreError::Db(e.to_string()))
    }

    pub fn set_sync_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.db
            .execute(
                "INSERT INTO sync_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        Ok(())
    }

    /// Return this machine's persistent random device ID (generated once on
    /// first sync).
    pub fn sync_device_id(&self) -> Result<String, StoreError> {
        if let Some(existing) = self.sync_meta(META_DEVICE_ID)? {
            if !existing.is_empty() {
                return Ok(existing);
            }
        }
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).map_err(|e| StoreError::Crypto(e.to_string()))?;
        let mut id = String::with_capacity(16);
        for b in bytes {
            id.push_str(&format!("{b:02x}"));
        }
        self.set_sync_meta(META_DEVICE_ID, &id)?;
        Ok(id)
    }

    // -------------------------------------------------------------------
    // Snapshot export / atomic import
    // -------------------------------------------------------------------

    /// Export all synced tables into a [`SyncPayload`] with decrypted
    /// credentials & proxy passwords (caller encrypts the full snapshot with
    /// the user's E2EE sync passphrase before upload).
    ///
    /// `connection_history` is intentionally NOT exported.
    pub fn export_sync_payload(&self) -> Result<SyncPayload, StoreError> {
        let mut groups = Vec::new();
        for kind in [GroupKind::Host, GroupKind::Snippet, GroupKind::Tunnel] {
            groups.extend(self.groups(kind)?);
        }
        groups.sort_by_key(|g| g.id);

        let raw_proxies = self.proxies()?;
        let mut proxies = Vec::with_capacity(raw_proxies.len());
        for p in raw_proxies {
            let password = match &p.password {
                Some(blob) if !blob.is_empty() => Some(self.decrypt_field(blob)?),
                _ => None,
            };
            proxies.push(SyncProxy {
                id: p.id,
                name: p.name,
                kind: p.kind,
                host: p.host,
                port: p.port,
                username: p.username,
                password,
                created_at: p.created_at,
            });
        }
        proxies.sort_by_key(|p| p.id);

        let mut credentials = self.credentials()?;
        credentials.sort_by_key(|c| c.id);

        let mut hosts = self.hosts()?;
        hosts.sort_by_key(|h| h.id);

        let mut tunnels = self.tunnels()?;
        tunnels.sort_by_key(|t| t.id);

        let mut snippets = self.snippets()?;
        snippets.sort_by_key(|s| s.id);

        let mut stmt = self
            .db
            .prepare(
                "SELECT host_id, command, created_at, updated_at \
                 FROM command_history ORDER BY host_id ASC, updated_at DESC, command ASC",
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(SyncCommandEntry {
                    host_id: row.get(0)?,
                    command: row.get(1)?,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            })
            .map_err(|e| StoreError::Db(e.to_string()))?;
        let mut command_history = Vec::new();
        for r in rows {
            command_history.push(r.map_err(|e| StoreError::Db(e.to_string()))?);
        }

        Ok(SyncPayload {
            groups,
            proxies,
            credentials,
            hosts,
            tunnels,
            snippets,
            command_history,
            themes: Default::default(),
            active_theme: None,
        })
    }

    /// Atomically replace all synced tables with `payload` inside a single
    /// SQLite transaction, re-encrypting every credential and proxy password
    /// with this machine's local `.key`.
    ///
    /// Leaves `connection_history`, `ai_secrets`, `sync_secrets`, and
    /// `sync_meta` completely untouched.
    pub fn apply_sync_payload(&self, payload: &SyncPayload) -> Result<(), StoreError> {
        let tx = self
            .db
            .unchecked_transaction()
            .map_err(|e| StoreError::Db(e.to_string()))?;

        // 1. Clear synced tables in reverse FK order.
        for sql in [
            "DELETE FROM command_history",
            "DELETE FROM tunnels",
            "DELETE FROM snippets",
            "DELETE FROM hosts",
            "DELETE FROM credentials",
            "DELETE FROM proxies",
            "DELETE FROM groups",
        ] {
            tx.execute(sql, [])
                .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 2. Groups
        for g in &payload.groups {
            tx.execute(
                "INSERT INTO groups (id, name, kind, sort_order, created_at, favorite) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    g.id,
                    g.name,
                    g.kind.as_str(),
                    g.sort_order,
                    g.created_at,
                    g.favorite as i64,
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 3. Proxies (re-encrypted with local key)
        for p in &payload.proxies {
            let pw_blob: Option<Vec<u8>> = match &p.password {
                Some(pw) if !pw.is_empty() => Some(self.encrypt_field(pw)?),
                _ => None,
            };
            tx.execute(
                "INSERT INTO proxies (id, name, kind, host, port, username, password, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    p.id,
                    p.name,
                    proxy_kind_str(p.kind),
                    p.host,
                    p.port,
                    p.username.as_deref().unwrap_or(""),
                    pw_blob,
                    p.created_at,
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 4. Credentials (re-encrypted with local key)
        for c in &payload.credentials {
            let secret = self.encrypt_field(&c.secret)?;
            let private_key = self.encrypt_field(&c.private_key)?;
            let public_key = self.encrypt_field(&c.public_key)?;
            let certificate = self.encrypt_field(&c.certificate)?;
            tx.execute(
                "INSERT INTO credentials \
                 (id, name, kind, anonymous, secret, private_key, private_key_kind, public_key, certificate) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    c.id,
                    c.name,
                    cred_kind_str(c.kind),
                    c.anonymous as i64,
                    secret,
                    private_key,
                    pk_kind_str(c.private_key_kind),
                    public_key,
                    certificate,
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 5. Hosts — pass 1 inserts with `jump_host_id = NULL` so forward
        //    references never trip FK checks; pass 2 wires `jump_host_id`.
        for h in &payload.hosts {
            tx.execute(
                "INSERT INTO hosts \
                 (id, name, host, port, username, credential_id, kind, last_login, favorite, \
                  proxy_id, group_id, startup_command, serial_baud_rate, serial_data_bits, \
                  serial_parity, serial_stop_bits, serial_flow_control, jump_host_id, os_id) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,NULL,?18)",
                params![
                    h.id,
                    h.name,
                    h.host,
                    h.port,
                    h.username,
                    h.credential_id,
                    host_kind_str(h.kind),
                    h.last_login,
                    h.favorite as i64,
                    h.proxy_id,
                    h.group_id,
                    h.startup_command,
                    h.serial_baud_rate,
                    h.serial_data_bits,
                    h.serial_parity,
                    h.serial_stop_bits,
                    h.serial_flow_control,
                    h.os_id.as_deref().unwrap_or(""),
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }
        for h in &payload.hosts {
            if let Some(jid) = h.jump_host_id {
                tx.execute(
                    "UPDATE hosts SET jump_host_id = ?1 WHERE id = ?2",
                    params![jid, h.id],
                )
                .map_err(|e| StoreError::Db(e.to_string()))?;
            }
        }

        // 6. Tunnels
        for t in &payload.tunnels {
            tx.execute(
                "INSERT INTO tunnels \
                 (id, name, host_id, kind, bind_addr, bind_port, target_host, target_port, created_at, favorite, group_id) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![
                    t.id,
                    t.name,
                    t.host_id,
                    t.kind.as_str(),
                    t.bind_addr,
                    t.bind_port,
                    t.target_host,
                    t.target_port,
                    t.created_at,
                    t.favorite as i64,
                    t.group_id,
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 7. Snippets
        for s in &payload.snippets {
            tx.execute(
                "INSERT INTO snippets (id, name, command, created_at, favorite, group_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    s.id,
                    s.name,
                    s.command,
                    s.created_at,
                    s.favorite as i64,
                    s.group_id,
                ],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        // 8. Command history
        for c in &payload.command_history {
            tx.execute(
                "INSERT INTO command_history (host_id, command, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![c.host_id, c.command, c.created_at, c.updated_at],
            )
            .map_err(|e| StoreError::Db(e.to_string()))?;
        }

        tx.commit().map_err(|e| StoreError::Db(e.to_string()))?;
        Ok(())
    }
}

fn cred_kind_str(k: CredentialKind) -> &'static str {
    match k {
        CredentialKind::Password => "Password",
        CredentialKind::Certificate => "Certificate",
    }
}

fn pk_kind_str(k: PrivateKeyKind) -> &'static str {
    match k {
        PrivateKeyKind::Content => "Content",
        PrivateKeyKind::Path => "Path",
    }
}

fn host_kind_str(k: HostKind) -> &'static str {
    match k {
        HostKind::Ssh => "Ssh",
        HostKind::Telnet => "Telnet",
        HostKind::Serial => "Serial",
    }
}

fn proxy_kind_str(k: ProxyKind) -> &'static str {
    match k {
        ProxyKind::None => "none",
        ProxyKind::Socks5 => "socks5",
        ProxyKind::Http => "http",
        ProxyKind::Https => "https",
    }
}
