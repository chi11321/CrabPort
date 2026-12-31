//! Deterministic smart-merge for resolving sync conflicts when both local and
//! remote snapshots diverged since the last sync.
//!
//! Merge rules:
//! - Non-conflicting additions from BOTH sides are preserved.
//! - Entities are matched by stable natural keys (not raw SQLite auto-increment
//!   IDs, which diverge across machines), and all foreign keys (`group_id`,
//!   `proxy_id`, `credential_id`, `jump_host_id`, `host_id`) are cleanly
//!   remapped onto fresh sequential IDs in the merged snapshot.
//! - When the same entity exists on both sides, the newer snapshot
//!   (`exported_at`) wins for scalar edits, while additive fields (`favorite`,
//!   `last_login`, `os_id`) are merged without losing data.
//! - Command history is unioned per host keeping `min(created_at)` and
//!   `max(updated_at)`, then LRU-capped at 300 entries per host.
//! - Custom themes are unioned by filename; conflicts keep the newer snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::credential::{
    CredentialEntry, CredentialKind, GroupEntry, GroupKind, HostEntry, HostKind, ProxyKind,
    SnippetEntry, TunnelEntry, TunnelKind,
};

use super::snapshot::{SNAPSHOT_VERSION, SyncCommandEntry, SyncPayload, SyncProxy, SyncSnapshot};

const MAX_COMMANDS_PER_HOST: usize = 300;

/// Merge `local` and `remote` snapshots into a single foreign-key-consistent
/// snapshot. `now_ts` is recorded as the merged snapshot's `exported_at`.
pub fn merge_snapshots(
    local: &SyncSnapshot,
    remote: &SyncSnapshot,
    device_id: String,
    now_ts: i64,
) -> SyncSnapshot {
    let prefer_remote = remote.exported_at >= local.exported_at;
    let (primary, secondary) = if prefer_remote {
        (&remote.payload, &local.payload)
    } else {
        (&local.payload, &remote.payload)
    };

    // --- 1. Groups (key: (kind, name)) ---
    let mut groups: Vec<GroupEntry> = Vec::new();
    let mut group_by_key: HashMap<(GroupKind, String), usize> = HashMap::new();
    let mut pri_group_map: HashMap<i64, i64> = HashMap::new();
    let mut sec_group_map: HashMap<i64, i64> = HashMap::new();

    for g in &primary.groups {
        let new_id = (groups.len() as i64) + 1;
        let key = (g.kind, g.name.clone());
        group_by_key.insert(key, groups.len());
        pri_group_map.insert(g.id, new_id);
        let mut cloned = g.clone();
        cloned.id = new_id;
        groups.push(cloned);
    }
    for g in &secondary.groups {
        let key = (g.kind, g.name.clone());
        if let Some(&idx) = group_by_key.get(&key) {
            groups[idx].favorite = groups[idx].favorite || g.favorite;
            sec_group_map.insert(g.id, groups[idx].id);
        } else {
            let new_id = (groups.len() as i64) + 1;
            group_by_key.insert(key, groups.len());
            sec_group_map.insert(g.id, new_id);
            let mut cloned = g.clone();
            cloned.id = new_id;
            groups.push(cloned);
        }
    }

    // --- 2. Proxies (key: (name, kind, host, port)) ---
    let mut proxies: Vec<SyncProxy> = Vec::new();
    let mut proxy_by_key: HashMap<(String, ProxyKind, String, u16), usize> = HashMap::new();
    let mut pri_proxy_map: HashMap<i64, i64> = HashMap::new();
    let mut sec_proxy_map: HashMap<i64, i64> = HashMap::new();

    for p in &primary.proxies {
        let new_id = (proxies.len() as i64) + 1;
        let key = (p.name.clone(), p.kind, p.host.clone(), p.port);
        proxy_by_key.insert(key, proxies.len());
        pri_proxy_map.insert(p.id, new_id);
        let mut cloned = p.clone();
        cloned.id = new_id;
        proxies.push(cloned);
    }
    for p in &secondary.proxies {
        let key = (p.name.clone(), p.kind, p.host.clone(), p.port);
        if let Some(&idx) = proxy_by_key.get(&key) {
            sec_proxy_map.insert(p.id, proxies[idx].id);
        } else {
            let new_id = (proxies.len() as i64) + 1;
            proxy_by_key.insert(key, proxies.len());
            sec_proxy_map.insert(p.id, new_id);
            let mut cloned = p.clone();
            cloned.id = new_id;
            proxies.push(cloned);
        }
    }

    // --- 3. Named Credentials (key: (name, kind)) + Anonymous Credentials ---
    let mut credentials: Vec<CredentialEntry> = Vec::new();
    let mut named_cred_by_key: HashMap<(String, CredentialKind), usize> = HashMap::new();
    let mut pri_cred_map: HashMap<i64, i64> = HashMap::new();
    let mut sec_cred_map: HashMap<i64, i64> = HashMap::new();

    for c in &primary.credentials {
        let new_id = (credentials.len() as i64) + 1;
        if !c.anonymous {
            named_cred_by_key.insert((c.name.clone(), c.kind), credentials.len());
        }
        pri_cred_map.insert(c.id, new_id);
        let mut cloned = c.clone();
        cloned.id = new_id;
        credentials.push(cloned);
    }
    let sec_anon_creds: HashMap<i64, &CredentialEntry> = secondary
        .credentials
        .iter()
        .filter(|c| c.anonymous)
        .map(|c| (c.id, c))
        .collect();
    for c in secondary.credentials.iter().filter(|c| !c.anonymous) {
        let key = (c.name.clone(), c.kind);
        if let Some(&idx) = named_cred_by_key.get(&key) {
            sec_cred_map.insert(c.id, credentials[idx].id);
        } else {
            let new_id = (credentials.len() as i64) + 1;
            named_cred_by_key.insert(key, credentials.len());
            sec_cred_map.insert(c.id, new_id);
            let mut cloned = c.clone();
            cloned.id = new_id;
            credentials.push(cloned);
        }
    }

    // --- 4. Hosts (key: (kind, name, host, port, username)) ---
    type HostKey = (HostKind, String, String, u16, String);
    let host_key = |h: &HostEntry| -> HostKey {
        (
            h.kind,
            h.name.clone(),
            h.host.clone(),
            h.port,
            h.username.clone(),
        )
    };

    let mut hosts: Vec<HostEntry> = Vec::new();
    let mut host_by_key: HashMap<HostKey, usize> = HashMap::new();
    let mut pri_host_map: HashMap<i64, i64> = HashMap::new();
    let mut sec_host_map: HashMap<i64, i64> = HashMap::new();
    let mut raw_jump_links: Vec<(usize, bool, i64)> = Vec::new(); // (merged_idx, from_primary, old_jump_id)

    for h in &primary.hosts {
        let new_id = (hosts.len() as i64) + 1;
        let idx = hosts.len();
        host_by_key.insert(host_key(h), idx);
        pri_host_map.insert(h.id, new_id);
        if let Some(jid) = h.jump_host_id {
            raw_jump_links.push((idx, true, jid));
        }
        let mut cloned = h.clone();
        cloned.id = new_id;
        cloned.group_id = h.group_id.and_then(|id| pri_group_map.get(&id).copied());
        cloned.proxy_id = h.proxy_id.and_then(|id| pri_proxy_map.get(&id).copied());
        cloned.credential_id = h
            .credential_id
            .and_then(|id| pri_cred_map.get(&id).copied());
        cloned.jump_host_id = None;
        hosts.push(cloned);
    }

    for h in &secondary.hosts {
        let key = host_key(h);
        if let Some(&idx) = host_by_key.get(&key) {
            sec_host_map.insert(h.id, hosts[idx].id);
            hosts[idx].favorite = hosts[idx].favorite || h.favorite;
            hosts[idx].last_login = match (hosts[idx].last_login, h.last_login) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if hosts[idx].os_id.is_none() {
                hosts[idx].os_id = h.os_id.clone();
            }
        } else {
            // Unique host from secondary: carry over its anonymous credential if it had one.
            let remapped_cred = h.credential_id.and_then(|old_cid| {
                if let Some(&mapped) = sec_cred_map.get(&old_cid) {
                    Some(mapped)
                } else if let Some(&anon) = sec_anon_creds.get(&old_cid) {
                    let new_cid = (credentials.len() as i64) + 1;
                    sec_cred_map.insert(old_cid, new_cid);
                    let mut cloned = anon.clone();
                    cloned.id = new_cid;
                    credentials.push(cloned);
                    Some(new_cid)
                } else {
                    None
                }
            });

            let new_id = (hosts.len() as i64) + 1;
            let idx = hosts.len();
            host_by_key.insert(key, idx);
            sec_host_map.insert(h.id, new_id);
            if let Some(jid) = h.jump_host_id {
                raw_jump_links.push((idx, false, jid));
            }
            let mut cloned = h.clone();
            cloned.id = new_id;
            cloned.group_id = h.group_id.and_then(|id| sec_group_map.get(&id).copied());
            cloned.proxy_id = h.proxy_id.and_then(|id| sec_proxy_map.get(&id).copied());
            cloned.credential_id = remapped_cred;
            cloned.jump_host_id = None;
            hosts.push(cloned);
        }
    }

    // Second pass: resolve jump_host_id without self-cycles.
    for (idx, from_primary, old_jump_id) in raw_jump_links {
        let mapped = if from_primary {
            pri_host_map.get(&old_jump_id).copied()
        } else {
            sec_host_map.get(&old_jump_id).copied()
        };
        if let Some(target_id) = mapped {
            if target_id != hosts[idx].id {
                hosts[idx].jump_host_id = Some(target_id);
            }
        }
    }

    // --- 5. Tunnels ---
    type TunnelKey = (String, TunnelKind, i64, String, u16, String, u16);
    let mut tunnels: Vec<TunnelEntry> = Vec::new();
    let mut tunnel_seen: HashSet<TunnelKey> = HashSet::new();

    for (list, host_map, group_map) in [
        (&primary.tunnels, &pri_host_map, &pri_group_map),
        (&secondary.tunnels, &sec_host_map, &sec_group_map),
    ] {
        for t in list {
            let Some(&new_host_id) = host_map.get(&t.host_id) else {
                continue;
            };
            let key: TunnelKey = (
                t.name.clone(),
                t.kind,
                new_host_id,
                t.bind_addr.clone(),
                t.bind_port,
                t.target_host.clone(),
                t.target_port,
            );
            if tunnel_seen.insert(key) {
                let mut cloned = t.clone();
                cloned.id = (tunnels.len() as i64) + 1;
                cloned.host_id = new_host_id;
                cloned.group_id = t.group_id.and_then(|id| group_map.get(&id).copied());
                tunnels.push(cloned);
            }
        }
    }

    // --- 6. Snippets (dedup by name; keep primary on collision) ---
    let mut snippets: Vec<SnippetEntry> = Vec::new();
    let mut snippet_by_name: HashMap<String, usize> = HashMap::new();

    for (list, group_map) in [
        (&primary.snippets, &pri_group_map),
        (&secondary.snippets, &sec_group_map),
    ] {
        for s in list {
            if let Some(&idx) = snippet_by_name.get(&s.name) {
                snippets[idx].favorite = snippets[idx].favorite || s.favorite;
            } else {
                let mut cloned = s.clone();
                cloned.id = (snippets.len() as i64) + 1;
                cloned.group_id = s.group_id.and_then(|id| group_map.get(&id).copied());
                snippet_by_name.insert(s.name.clone(), snippets.len());
                snippets.push(cloned);
            }
        }
    }

    // --- 7. Command history (union per remapped host, max updated_at, LRU 300) ---
    let mut cmd_map: HashMap<(i64, String), (i64, i64)> = HashMap::new();
    for (list, host_map) in [
        (&primary.command_history, &pri_host_map),
        (&secondary.command_history, &sec_host_map),
    ] {
        for c in list {
            let Some(&new_host_id) = host_map.get(&c.host_id) else {
                continue;
            };
            cmd_map
                .entry((new_host_id, c.command.clone()))
                .and_modify(|(created, updated)| {
                    *created = (*created).min(c.created_at);
                    *updated = (*updated).max(c.updated_at);
                })
                .or_insert((c.created_at, c.updated_at));
        }
    }
    let mut by_host: HashMap<i64, Vec<SyncCommandEntry>> = HashMap::new();
    for ((host_id, command), (created_at, updated_at)) in cmd_map {
        by_host.entry(host_id).or_default().push(SyncCommandEntry {
            host_id,
            command,
            created_at,
            updated_at,
        });
    }
    let mut command_history: Vec<SyncCommandEntry> = Vec::new();
    let mut host_ids: Vec<i64> = by_host.keys().copied().collect();
    host_ids.sort_unstable();
    for hid in host_ids {
        let mut list = by_host.remove(&hid).unwrap_or_default();
        list.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.command.cmp(&b.command)));
        list.truncate(MAX_COMMANDS_PER_HOST);
        command_history.extend(list);
    }

    // --- 8. Custom themes (union; primary wins on filename collision) ---
    let mut themes: BTreeMap<String, String> = secondary.themes.clone();
    for (name, content) in &primary.themes {
        themes.insert(name.clone(), content.clone());
    }

    let active_theme = primary
        .active_theme
        .clone()
        .or_else(|| secondary.active_theme.clone());

    SyncSnapshot {
        version: SNAPSHOT_VERSION,
        exported_at: now_ts,
        device_id,
        payload: SyncPayload {
            groups,
            proxies,
            credentials,
            hosts,
            tunnels,
            snippets,
            command_history,
            themes,
            active_theme,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential::PrivateKeyKind;

    fn sample_host(id: i64, name: &str, host: &str, cred_id: Option<i64>) -> HostEntry {
        HostEntry {
            id,
            name: name.into(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            credential_id: cred_id,
            kind: HostKind::Ssh,
            last_login: Some(100),
            favorite: false,
            proxy_id: None,
            group_id: None,
            startup_command: String::new(),
            serial_baud_rate: None,
            serial_data_bits: None,
            serial_parity: None,
            serial_stop_bits: None,
            serial_flow_control: None,
            jump_host_id: None,
            os_id: None,
        }
    }

    fn empty_snapshot(ts: i64, dev: &str) -> SyncSnapshot {
        SyncSnapshot {
            version: SNAPSHOT_VERSION,
            exported_at: ts,
            device_id: dev.into(),
            payload: SyncPayload {
                groups: vec![],
                proxies: vec![],
                credentials: vec![],
                hosts: vec![],
                tunnels: vec![],
                snippets: vec![],
                command_history: vec![],
                themes: BTreeMap::new(),
                active_theme: None,
            },
        }
    }

    #[test]
    fn smart_merge_preserves_both_sides_additions_and_remaps_fks() {
        let mut local = empty_snapshot(1000, "dev-a");
        local.payload.credentials.push(CredentialEntry {
            id: 10,
            name: "shared-key".into(),
            kind: CredentialKind::Password,
            anonymous: false,
            secret: "old-pass".into(),
            private_key: String::new(),
            private_key_kind: PrivateKeyKind::Content,
            public_key: String::new(),
            certificate: String::new(),
        });
        local
            .payload
            .hosts
            .push(sample_host(1, "prod", "10.0.0.1", Some(10)));
        local
            .payload
            .hosts
            .push(sample_host(2, "local-only", "10.0.0.2", Some(10)));
        local.payload.command_history.push(SyncCommandEntry {
            host_id: 1,
            command: "uptime".into(),
            created_at: 50,
            updated_at: 200,
        });
        local
            .payload
            .themes
            .insert("local-theme.toml".into(), "name = 'Local'".into());

        let mut remote = empty_snapshot(2000, "dev-b");
        remote.payload.credentials.push(CredentialEntry {
            id: 99,
            name: "shared-key".into(),
            kind: CredentialKind::Password,
            anonymous: false,
            secret: "new-pass".into(),
            private_key: String::new(),
            private_key_kind: PrivateKeyKind::Content,
            public_key: String::new(),
            certificate: String::new(),
        });
        remote
            .payload
            .hosts
            .push(sample_host(5, "prod", "10.0.0.1", Some(99)));
        remote
            .payload
            .hosts
            .push(sample_host(6, "remote-only", "10.0.0.3", Some(99)));
        remote.payload.command_history.push(SyncCommandEntry {
            host_id: 5,
            command: "uptime".into(),
            created_at: 60,
            updated_at: 500,
        });
        remote.payload.command_history.push(SyncCommandEntry {
            host_id: 5,
            command: "df -h".into(),
            created_at: 100,
            updated_at: 300,
        });
        remote
            .payload
            .themes
            .insert("remote-theme.toml".into(), "name = 'Remote'".into());

        let merged = merge_snapshots(&local, &remote, "dev-a".into(), 3000);
        // 3 unique hosts: prod, remote-only, local-only
        assert_eq!(merged.payload.hosts.len(), 3);
        // 1 deduplicated credential with remote's newer secret
        assert_eq!(merged.payload.credentials.len(), 1);
        assert_eq!(merged.payload.credentials[0].secret, "new-pass");
        let cred_id = merged.payload.credentials[0].id;
        assert!(
            merged
                .payload
                .hosts
                .iter()
                .all(|h| h.credential_id == Some(cred_id))
        );
        // Command history unioned & max updated_at kept
        let prod_id = merged
            .payload
            .hosts
            .iter()
            .find(|h| h.name == "prod")
            .unwrap()
            .id;
        let prod_cmds: Vec<_> = merged
            .payload
            .command_history
            .iter()
            .filter(|c| c.host_id == prod_id)
            .collect();
        assert_eq!(prod_cmds.len(), 2);
        assert_eq!(prod_cmds[0].command, "uptime");
        assert_eq!(prod_cmds[0].updated_at, 500);
        assert_eq!(prod_cmds[0].created_at, 50);
        // Both custom themes preserved
        assert!(merged.payload.themes.contains_key("local-theme.toml"));
        assert!(merged.payload.themes.contains_key("remote-theme.toml"));
    }
}
