use std::sync::Arc;

use parking_lot::RwLock;
use russh::{
    Channel, ChannelMsg,
    client::{self, Msg},
};
use tokio::sync::Mutex as TokioMutex;

use crabport_terminal::terminal::{
    CpuStats, DiskEntry, DiskStats, ExecCancel, ExecOutput, MemoryStats, NetworkStats,
    RemoteMetrics, RemoteStatus, detect_os_id_from_probe,
};

use crate::backend::MonitorState;
use crate::handler::SshHandler;
use crate::session::SshConnectionInfo;

// ---------------------------------------------------------------------------
// Monitor loop — periodically collects latency / memory / network via SSH exec
// ---------------------------------------------------------------------------

pub(crate) async fn monitor_loop(
    handle: Arc<TokioMutex<client::Handle<SshHandler>>>,
    _info: SshConnectionInfo,
    monitor: Arc<RwLock<MonitorState>>,
) {
    let mut prev_net_sent: u64 = 0;
    let mut prev_net_recv: u64 = 0;
    // The first sample has no previous counters to diff against, so it reports
    // the totals as "no rate" and only seeds them (same as before the
    // combined-exec change). It also piggybacks a lightweight one-shot OS
    // probe (`uname -s` + `/etc/os-release`) with zero extra SSH round trips.
    let mut first_sample = true;
    let mut detected_os: Option<Arc<str>> = None;

    // One combined exec per sample. The collectors used to run as five
    // separate `channel_open_session` + `exec` round trips (a latency probe,
    // `cat /proc/meminfo`, `cat /proc/loadavg`, `nproc`, `df`, `cat
    // /proc/net/dev`) while holding the shared handle lock. On a
    // high-latency link that is seconds of lock time per tick for data that
    // only feeds a status chip, and each exec blocks SFTP work sharing the
    // same handle. The commands are all cheap and read-only, so they run as
    // one shell command with markers between sections and are split apart
    // locally.
    const SAMPLE_CMD: &str = concat!(
        "echo __MEM__; cat /proc/meminfo 2>/dev/null; ",
        "echo __LOAD__; cat /proc/loadavg 2>/dev/null; ",
        "echo __NCPU__; (nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null); ",
        "echo __DISK__; (df -kPT 2>/dev/null || df -kP 2>/dev/null); ",
        "echo __NET__; cat /proc/net/dev 2>/dev/null",
    );
    const FIRST_SAMPLE_CMD: &str = concat!(
        "echo __OS__; uname -s 2>/dev/null; cat /etc/os-release 2>/dev/null | head -n 12; ",
        "echo __MEM__; cat /proc/meminfo 2>/dev/null; ",
        "echo __LOAD__; cat /proc/loadavg 2>/dev/null; ",
        "echo __NCPU__; (nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null); ",
        "echo __DISK__; (df -kPT 2>/dev/null || df -kP 2>/dev/null); ",
        "echo __NET__; cat /proc/net/dev 2>/dev/null",
    );

    /// How often the remote metrics are sampled. The toolbar only shows a
    /// handful of numbers, and every sample costs an SSH exec plus
    /// (because the lock is shared) a window where SFTP and tunnel setup
    /// queue behind it — so this is deliberately not per-second.
    const SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);

    loop {
        // Skip if disconnected — checked before the exec so a session that
        // already dropped does not pay for one more round trip.
        {
            let m = monitor.read();
            if m.status == RemoteStatus::Disconnected {
                return;
            }
        }

        let cmd = if detected_os.is_none() {
            FIRST_SAMPLE_CMD
        } else {
            SAMPLE_CMD
        };
        let sample = {
            let h = handle.lock().await;
            exec_and_read_timed(&h, cmd).await
        };

        let (latency_ms, output): (Option<u32>, String) = sample.unwrap_or_default();

        let sections = split_sections(&output);
        if detected_os.is_none() && !sections.os_info.trim().is_empty() {
            let mut lines = sections.os_info.lines();
            let uname_s = lines.next().unwrap_or_default();
            let os_release: String = lines.collect::<Vec<_>>().join("\n");
            if let Some(slug) = detect_os_id_from_probe(uname_s, &os_release) {
                detected_os = Some(Arc::from(slug));
            }
        }
        let memory = parse_meminfo(&sections.meminfo);
        let cpu = parse_cpu(
            &sections.loadavg,
            Some(sections.ncpus.trim()).filter(|s| !s.is_empty()),
        );
        let disk = parse_df(&sections.df);
        let network = parse_net_dev(&sections.netdev).and_then(|net| {
            if first_sample {
                prev_net_sent = net.bytes_sent;
                prev_net_recv = net.bytes_recv;
                return None;
            }
            let rate_sent = net.bytes_sent.saturating_sub(prev_net_sent);
            let rate_recv = net.bytes_recv.saturating_sub(prev_net_recv);
            prev_net_sent = net.bytes_sent;
            prev_net_recv = net.bytes_recv;
            Some(NetworkStats {
                bytes_sent: rate_sent,
                bytes_recv: rate_recv,
            })
        });
        first_sample = false;

        // ---- Update shared state ----
        {
            let mut m = monitor.write();
            m.metrics = RemoteMetrics {
                latency_ms,
                memory,
                cpu,
                disk,
                network,
                os_id: detected_os.clone(),
            };
        }

        tokio::time::sleep(SAMPLE_INTERVAL).await;
    }
}

/// The sections of one combined sample command.
#[derive(Default)]
struct Sample {
    os_info: String,
    meminfo: String,
    loadavg: String,
    ncpus: String,
    df: String,
    netdev: String,
}

/// Split a combined `echo __MARK__` sample into its sections. Marker lines
/// are matched on the trimmed line, so ordinary output cannot be mistaken for
/// a section boundary.
fn split_sections(output: &str) -> Sample {
    let mut sample = Sample::default();
    let mut target: Option<&mut String> = None;
    for line in output.lines() {
        match line.trim() {
            "__OS__" => {
                target = Some(&mut sample.os_info);
                continue;
            }
            "__MEM__" => {
                target = Some(&mut sample.meminfo);
                continue;
            }
            "__LOAD__" => {
                target = Some(&mut sample.loadavg);
                continue;
            }
            "__NCPU__" => {
                target = Some(&mut sample.ncpus);
                continue;
            }
            "__DISK__" => {
                target = Some(&mut sample.df);
                continue;
            }
            "__NET__" => {
                target = Some(&mut sample.netdev);
                continue;
            }
            _ => {}
        }
        if let Some(buf) = target.as_deref_mut() {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    sample
}

/// Parse `/proc/meminfo` output into memory stats. Values are in kB;
/// `used` is derived as `MemTotal - MemAvailable`. Returns `None` when
/// `MemTotal` is missing/zero (not a Linux-style meminfo).
fn parse_meminfo(output: &str) -> Option<MemoryStats> {
    let mut total: u64 = 0;
    let mut available: u64 = 0;

    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let value = parts[1].parse::<u64>().unwrap_or(0);
        // /proc/meminfo values are in kB
        if parts[0].starts_with("MemTotal") {
            total = value * 1024;
        } else if parts[0].starts_with("MemAvailable") {
            available = value * 1024;
        }
    }

    if total == 0 {
        return None;
    }

    Some(MemoryStats {
        total,
        used: total.saturating_sub(available),
    })
}

/// Derive the usage percentage from `/proc/loadavg` output plus the raw
/// CPU-count command output (`None` / unparseable → assume 1 core). See
/// the combined sample for the rationale behind the load-average proxy.
fn parse_cpu(loadavg: &str, ncpus_raw: Option<&str>) -> Option<CpuStats> {
    let first = loadavg.split_whitespace().next()?;
    let load = first.parse::<f32>().ok()?;

    let ncpus: f32 = ncpus_raw
        .and_then(|s| s.trim().parse::<f32>().ok())
        .map(|n| if n > 0.0 { n } else { 1.0 })
        .unwrap_or(1.0);

    let usage_pct = ((load / ncpus) * 100.0).clamp(0.0, 100.0);
    Some(CpuStats { usage_pct })
}

fn is_pseudo_df_fs_type(fs_type: &str) -> bool {
    matches!(
        fs_type.to_ascii_lowercase().as_str(),
        "tmpfs"
            | "devtmpfs"
            | "devfs"
            | "squashfs"
            | "overlay"
            | "proc"
            | "sysfs"
            | "cgroup"
            | "cgroup2"
            | "devpts"
            | "autofs"
            | "efivarfs"
            | "ramfs"
            | "tracefs"
            | "debugfs"
            | "securityfs"
            | "mqueue"
            | "hugetlbfs"
            | "pstore"
            | "bpf"
            | "nsfs"
            | "configfs"
            | "fusectl"
            | "rpc_pipefs"
            | "iso9660"
            | "udf"
            | "fuse.lxcfs"
            | "fuse.portal"
            | "fuse.gvfsd-fuse"
            | "fuse.snapfuse"
    )
}

fn is_pseudo_df_filesystem(fs: &str) -> bool {
    let lower = fs.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "tmpfs" | "devtmpfs" | "udev" | "devfs" | "none" | "overlay" | "shm" | "run" | "efivarfs"
    ) || lower.starts_with("/dev/loop")
        || lower.starts_with("map ")
}

fn is_system_df_mount(mount: &str) -> bool {
    let mp = mount.trim_end_matches('/');
    let mp = if mp.is_empty() { "/" } else { mp };
    mp == "/dev"
        || mp.starts_with("/dev/")
        || mp == "/proc"
        || mp.starts_with("/proc/")
        || mp == "/sys"
        || mp.starts_with("/sys/")
        || mp == "/run"
        || mp.starts_with("/run/")
        || mp.starts_with("/snap/")
        || mp == "/boot/efi"
        || mp == "/boot/firmware"
        || mp.starts_with("/System/Volumes/")
        || mp == "/Volumes/Recovery"
        || mp.starts_with("/Volumes/.timemachine")
        || mp == "/private/var/vm"
        || mp.starts_with("/var/lib/docker/")
        || mp.starts_with("/var/lib/containerd/")
        || mp.starts_with("/var/lib/kubelet/")
}

/// Parse `df -kPT` (preferred, with filesystem `Type` column) or `df -kP`
/// output into an aggregated multi-disk [`DiskStats`] snapshot.
///
/// Filters out pseudo/virtual filesystems and system sibling mounts,
/// deduplicates repeated block devices (e.g. bind mounts / btrfs subvolumes),
/// orders `/` first followed by remaining mounts by capacity descending, and
/// sums `total` / `used` across all real volumes. Falls back to the unfiltered
/// `/` (or largest) entry in minimal container environments where `/` itself
/// is an `overlay`.
fn parse_df(output: &str) -> Option<DiskStats> {
    struct RawDfRow {
        filesystem: String,
        fs_type: Option<String>,
        mount_point: String,
        total: u64,
        used: u64,
    }

    let mut lines = output.lines().filter(|l| !l.trim().is_empty());
    let header = lines.next()?;
    let header_parts: Vec<&str> = header.split_whitespace().collect();
    let has_type = header_parts
        .get(1)
        .is_some_and(|col| col.eq_ignore_ascii_case("type"));

    let mut raw_rows: Vec<RawDfRow> = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.split_whitespace().collect();
        // Locate the capacity column (`NN%` or `-`) whose preceding three
        // columns are numeric `1024-blocks`, `Used`, `Available`. Scanning
        // this way handles both `df -kPT` and `df -kP` as well as mount points
        // containing spaces (e.g. `/Volumes/My Drive`).
        let min_cap_idx = if has_type { 5 } else { 4 };
        let cap_idx = (min_cap_idx..parts.len().saturating_sub(1)).find(|&i| {
            let tok = parts[i];
            let is_cap = tok == "-"
                || (tok.ends_with('%') && tok[..tok.len() - 1].parse::<u64>().is_ok());
            is_cap
                && parts[i - 3].parse::<u64>().is_ok()
                && parts[i - 2].parse::<u64>().is_ok()
                && parts[i - 1].parse::<u64>().is_ok()
        });
        let Some(cap_idx) = cap_idx else {
            continue;
        };

        let total_kb = parts[cap_idx - 3].parse::<u64>().ok()?;
        let used_kb = parts[cap_idx - 2].parse::<u64>().ok()?;
        let total = total_kb.saturating_mul(1024);
        let used = used_kb.saturating_mul(1024);
        if total == 0 {
            continue;
        }

        let mount_point = parts[cap_idx + 1..].join(" ");
        let (filesystem, fs_type) = if has_type {
            (
                parts[..cap_idx - 4].join(" "),
                Some(parts[cap_idx - 4].to_string()),
            )
        } else {
            (parts[..cap_idx - 3].join(" "), None)
        };

        raw_rows.push(RawDfRow {
            filesystem,
            fs_type,
            mount_point,
            total,
            used,
        });
    }

    if raw_rows.is_empty() {
        return None;
    }

    let mut filtered: Vec<&RawDfRow> = raw_rows
        .iter()
        .filter(|r| {
            !r.fs_type.as_deref().is_some_and(is_pseudo_df_fs_type)
                && !is_pseudo_df_filesystem(&r.filesystem)
                && !is_system_df_mount(&r.mount_point)
        })
        .collect();

    // Container fallback (e.g. `/` is overlayfs and no physical devices exist).
    if filtered.is_empty() {
        let pick = raw_rows
            .iter()
            .find(|r| r.mount_point == "/")
            .or_else(|| raw_rows.iter().max_by_key(|r| r.total))?;
        return DiskStats::from_entries(vec![DiskEntry {
            mount_point: pick.mount_point.clone(),
            name: pick.filesystem.clone(),
            total: pick.total,
            used: pick.used,
        }]);
    }

    // Prefer `/` and shorter mount paths when deduplicating identical devices.
    filtered.sort_by(|a, b| {
        (b.mount_point == "/")
            .cmp(&(a.mount_point == "/"))
            .then_with(|| a.mount_point.len().cmp(&b.mount_point.len()))
            .then_with(|| b.total.cmp(&a.total))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });

    let mut seen_mounts = std::collections::HashSet::new();
    let mut seen_devices = std::collections::HashSet::new();
    let mut entries: Vec<DiskEntry> = Vec::with_capacity(filtered.len());
    for r in filtered {
        if !seen_mounts.insert(r.mount_point.as_str()) {
            continue;
        }
        if !r.filesystem.is_empty() && !seen_devices.insert(r.filesystem.as_str()) {
            continue;
        }
        entries.push(DiskEntry {
            mount_point: r.mount_point.clone(),
            name: r.filesystem.clone(),
            total: r.total,
            used: r.used,
        });
    }

    // Display order: `/` first, then largest capacity first, then mount point.
    entries.sort_by(|a, b| {
        (b.mount_point == "/")
            .cmp(&(a.mount_point == "/"))
            .then_with(|| b.total.cmp(&a.total))
            .then_with(|| a.mount_point.cmp(&b.mount_point))
    });

    DiskStats::from_entries(entries)
}

/// Parse `/proc/net/dev` output, summing receive/transmit byte counters
/// across all interfaces.
fn parse_net_dev(output: &str) -> Option<NetworkStats> {
    let mut bytes_recv: u64 = 0;
    let mut bytes_sent: u64 = 0;

    for line in output.lines() {
        let trimmed = line.trim();
        // Skip header lines
        if !trimmed.contains(':') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        if parts.len() < 2 {
            continue;
        }
        let fields: Vec<&str> = parts[1].split_whitespace().collect();
        if fields.len() < 10 {
            continue;
        }
        // Fields: receive bytes (0) | ... | transmit bytes (8) | ...
        bytes_recv += fields[0].parse::<u64>().unwrap_or(0);
        bytes_sent += fields[8].parse::<u64>().unwrap_or(0);
    }

    Some(NetworkStats {
        bytes_sent,
        bytes_recv,
    })
}

/// Like [`exec_and_read`], but also reports the time to the first output
/// byte — a round-trip measure suitable for the connection's latency chip.
///
/// The command's first line is echoed before any real work, so the first
/// packet back arrives one round trip after the exec, independent of how long
/// the command itself takes to run.
pub(crate) async fn exec_and_read_timed(
    handle: &client::Handle<SshHandler>,
    cmd: &str,
) -> Option<(Option<u32>, String)> {
    let start = std::time::Instant::now();
    let mut ch = handle.channel_open_session().await.ok()?;
    if ch.exec(true, cmd).await.is_err() {
        return None;
    }

    let mut first_byte_ms = None;
    let mut output = Vec::new();
    loop {
        match ch.wait().await {
            Some(ChannelMsg::Data { data }) => {
                if first_byte_ms.is_none() {
                    first_byte_ms = Some(start.elapsed().as_millis() as u32);
                }
                output.extend_from_slice(&data);
            }
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
            _ => {}
        }
    }

    Some((first_byte_ms, String::from_utf8(output).ok()?))
}

/// Execute a command over SSH and read all its stdout output.
pub(crate) async fn exec_and_read(
    handle: &client::Handle<SshHandler>,
    cmd: &str,
) -> Option<String> {
    let mut ch = handle.channel_open_session().await.ok()?;
    if ch.exec(true, cmd).await.is_err() {
        return None;
    }

    let mut output = Vec::new();
    loop {
        match ch.wait().await {
            Some(ChannelMsg::Data { data }) => {
                output.extend_from_slice(&data);
            }
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
            _ => {}
        }
    }

    String::from_utf8(output).ok()
}

/// Execute a command over SSH, returning `(exit_code, combined_stdout_stderr)`.
///
/// Used by the gzip-staged transfer methods to run `gzip`/`gunzip` on the
/// remote and verify they succeeded. stdout and stderr are merged so error
/// messages reach the caller regardless of which stream the server wrote
/// them to.
///
/// If the channel dies before delivering an `ExitStatus` (e.g. the server
/// killed the process), returns `(127, <captured output>)` — 127 is the
/// conventional "command not found / abnormal exit" code.
pub(crate) async fn exec_with_status(
    handle: &client::Handle<SshHandler>,
    cmd: &str,
) -> (u32, String) {
    let mut ch = match handle.channel_open_session().await {
        Ok(ch) => ch,
        Err(e) => return (127, format!("failed to open channel: {e}")),
    };
    if ch.exec(true, cmd).await.is_err() {
        return (127, "failed to start exec".to_string());
    }

    let mut output = Vec::new();
    // Default to 127 so a missing `ExitStatus` (e.g. the channel was closed
    // by the remote before reporting one) is treated as a failure rather
    // than silently succeeding. The actual exit status, when delivered,
    // overrides this below.
    let mut exit_code = 127;
    // Track whether we've seen an explicit `ExitStatus`. russh *can*
    // deliver `Eof` before `ExitStatus` on some servers, so we must not
    // break out of the loop on `Eof` alone — we keep draining until we
    // either see `ExitStatus` or the channel is fully closed (`Close`/
    // `None`). Without this, we'd return the 127 default for commands
    // that actually succeeded.
    let mut saw_exit_status = false;
    loop {
        match ch.wait().await {
            // russh delivers stdout and stderr on separate message variants
            // — capture both into the same buffer.
            Some(ChannelMsg::Data { data }) => output.extend_from_slice(&data),
            Some(ChannelMsg::ExtendedData { data, .. }) => output.extend_from_slice(&data),
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit_code = exit_status;
                saw_exit_status = true;
            }
            // Only break once we've either seen the exit status or the
            // channel is fully closed. `Eof` alone is not enough — the
            // `ExitStatus` may still arrive afterwards.
            Some(ChannelMsg::Close) | None => break,
            Some(ChannelMsg::Eof) if saw_exit_status => break,
            _ => {}
        }
    }

    (exit_code, String::from_utf8_lossy(&output).into_owned())
}

/// Open a session channel and start `cmd` as an exec, returning the channel
/// to read — deliberately split from [`drain_exec_capture`] so callers can
/// drop the session-handle lock before the (possibly minutes-long) drain.
///
/// The command runs without a tty: anything that prompts for input fails or
/// waits for stdin that never comes, which is the intended safety net for
/// the agent's implicit execution mode.
pub(crate) async fn start_exec_capture(
    handle: &client::Handle<SshHandler>,
    cmd: &str,
) -> Result<Channel<Msg>, String> {
    let ch = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("failed to open channel: {e}"))?;
    ch.exec(true, cmd)
        .await
        .map_err(|e| format!("failed to start exec: {e}"))?;
    Ok(ch)
}

/// How often [`drain_exec_capture`] re-checks the cancel token while it
/// waits for more output. Bounds how long a stopped command keeps running.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Read a started exec channel to completion, giving up after `timeout` or
/// as soon as `cancel` is flipped.
///
/// stdout and stderr share the output buffer (in arrival order), matching
/// [`exec_with_status`]. On timeout or cancel the channel is closed — sshd
/// terminates the remote process when its channel goes away — and the
/// output captured so far is returned with [`ExecOutput::timed_out`] /
/// [`ExecOutput::cancelled`] set.
pub(crate) async fn drain_exec_capture(
    mut ch: Channel<Msg>,
    timeout: std::time::Duration,
    cancel: ExecCancel,
) -> ExecOutput {
    let mut output = Vec::new();
    let mut exit_code = None;
    let mut saw_exit_status = false;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cancel.is_cancelled() {
            let _ = ch.close().await;
            return ExecOutput {
                output: String::from_utf8_lossy(&output).into_owned(),
                exit_code: None,
                timed_out: false,
                cancelled: true,
            };
        }
        // Wake up regularly while waiting so a stopped command ends within a
        // poll tick instead of at its next (possibly never arriving)
        // message. Dropping `ch.wait()` is cancel-safe: it is a
        // `tokio::mpsc` receive underneath.
        let tick = (tokio::time::Instant::now() + CANCEL_POLL).min(deadline);
        let msg = match tokio::time::timeout_at(tick, ch.wait()).await {
            Ok(msg) => msg,
            Err(_) if tokio::time::Instant::now() >= deadline => {
                let _ = ch.close().await;
                return ExecOutput {
                    output: String::from_utf8_lossy(&output).into_owned(),
                    exit_code: None,
                    timed_out: true,
                    cancelled: false,
                };
            }
            // Poll tick: loop around to re-check the cancel token.
            Err(_) => continue,
        };
        match msg {
            // russh delivers stdout and stderr on separate message variants
            // — capture both into the same buffer.
            Some(ChannelMsg::Data { data }) => output.extend_from_slice(&data),
            Some(ChannelMsg::ExtendedData { data, .. }) => output.extend_from_slice(&data),
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit_code = Some(exit_status);
                saw_exit_status = true;
            }
            // `Eof` can arrive before `ExitStatus` on some servers — keep
            // draining until the status or a full close (same reasoning as
            // `exec_with_status`).
            Some(ChannelMsg::Close) | None => break,
            Some(ChannelMsg::Eof) if saw_exit_status => break,
            _ => {}
        }
    }
    ExecOutput {
        output: String::from_utf8_lossy(&output).into_owned(),
        exit_code,
        timed_out: false,
        cancelled: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The combined sample command is split on its marker lines, and each
    /// section is handed to the same parser the separate execs used, so the
    /// merge cannot change what the toolbar shows.
    #[test]
    fn combined_sample_splits_into_sections() {
        let output = "\n__MEM__\nMemTotal:       16384000 kB\nMemAvailable:    8192000 kB\n\
                      __LOAD__\n0.50 0.40 0.30 1/234 5678\n\
                      __NCPU__\n4\n\
                      __DISK__\nFilesystem 1024-blocks Used Available Capacity Mounted on\n\
                      /dev/sda1     10240000 5120000   5120000      50% /\n\
                      __NET__\nInter-|   Receive\n face |bytes\n    lo: 100 2 0 0 0 0 0 0 200 3 0 0 0 0 0 0\n";
        let sections = split_sections(output);

        let mem = parse_meminfo(&sections.meminfo).expect("meminfo parses");
        assert_eq!(mem.total, 16384000 * 1024);
        assert_eq!(mem.used, (16384000 - 8192000) * 1024);

        let cpu = parse_cpu(
            &sections.loadavg,
            Some(sections.ncpus.trim()).filter(|s| !s.is_empty()),
        )
        .expect("cpu parses");
        assert!((cpu.usage_pct - 12.5).abs() < 0.001);

        let disk = parse_df(&sections.df).expect("disk parses");
        assert_eq!(disk.total, 10240000 * 1024);

        let net = parse_net_dev(&sections.netdev).expect("network parses");
        assert_eq!(net.bytes_sent, 200);
        assert_eq!(net.bytes_recv, 100);
    }

    /// Output that never emits a marker yields empty sections rather than
    /// leaking one section's text into another.
    #[test]
    fn combined_sample_without_markers_is_empty() {
        let sections = split_sections("bash: cat: command not found\n");
        assert!(sections.meminfo.is_empty());
        assert!(sections.loadavg.is_empty());
        assert!(sections.df.is_empty());
        assert!(parse_meminfo(&sections.meminfo).is_none());
    }

    #[test]
    fn meminfo_parses_total_and_available() {
        let out = "MemTotal:       16384000 kB\n\
                   MemFree:         1024000 kB\n\
                   MemAvailable:    8192000 kB\n\
                   Buffers:          512000 kB\n";
        let m = parse_meminfo(out).expect("parses");
        assert_eq!(m.total, 16_384_000 * 1024);
        assert_eq!(m.used, (16_384_000 - 8_192_000) * 1024);
    }

    #[test]
    fn meminfo_without_total_is_none() {
        // e.g. a BSD host without /proc — cat prints an error to stderr and
        // nothing usable on stdout.
        assert!(parse_meminfo("").is_none());
        assert!(parse_meminfo("cat: /proc/meminfo: No such file\n").is_none());
    }

    #[test]
    fn cpu_usage_is_load_over_cores_clamped() {
        // load 2.0 on 4 cores → 50%.
        let c = parse_cpu("2.00 1.50 1.00 2/345 6789\n", Some("4\n")).unwrap();
        assert!((c.usage_pct - 50.0).abs() < 0.01);

        // Unknown core count assumes 1 core; load 0.5 → 50%.
        let c = parse_cpu("0.50 0.40 0.30 1/100 42\n", None).unwrap();
        assert!((c.usage_pct - 50.0).abs() < 0.01);

        // Overload clamps at 100%.
        let c = parse_cpu("64.0 60.0 55.0 9/999 1\n", Some("2")).unwrap();
        assert_eq!(c.usage_pct, 100.0);

        // Garbage load → None.
        assert!(parse_cpu("not-a-number", Some("4")).is_none());
        assert!(parse_cpu("", Some("4")).is_none());
    }

    #[test]
    fn df_aggregates_multiple_real_disks_with_root_first() {
        let out = "Filesystem     1024-blocks     Used Available Capacity Mounted on\n\
                   /dev/sda1         102400      51200     51200      50% /\n\
                   /dev/sdb1        1024000     102400    921600      10% /data\n";
        let d = parse_df(out).expect("parses");
        assert_eq!(d.total, (102_400 + 1_024_000) * 1024);
        assert_eq!(d.used, (51_200 + 102_400) * 1024);
        assert_eq!(d.disks.len(), 2);
        assert_eq!(d.disks[0].mount_point, "/");
        assert_eq!(d.disks[1].mount_point, "/data");
    }

    #[test]
    fn df_kpt_filters_virtual_and_dedups_bind_mounts() {
        let out = "Filesystem     Type     1024-blocks     Used Available Capacity Mounted on\n\
                   /dev/nvme0n1p2 ext4       100000000 40000000  60000000      40% /\n\
                   /dev/nvme0n1p2 ext4       100000000 40000000  60000000      40% /home\n\
                   tmpfs          tmpfs        8000000    12000   7988000       1% /run\n\
                   /dev/loop0     squashfs      100000   100000         0     100% /snap/core\n\
                   /dev/sda1      xfs        500000000 50000000 450000000      10% /mnt/my drive\n";
        let d = parse_df(out).expect("parses");
        assert_eq!(d.disks.len(), 2);
        assert_eq!(d.disks[0].mount_point, "/");
        assert_eq!(d.disks[1].mount_point, "/mnt/my drive");
        assert_eq!(d.total, (100_000_000 + 500_000_000) * 1024);
        assert_eq!(d.used, (40_000_000 + 50_000_000) * 1024);
    }

    #[test]
    fn df_overlay_container_falls_back_to_root() {
        let out = "Filesystem Type    1024-blocks     Used Available Capacity Mounted on\n\
                   overlay    overlay    50000000 10000000  40000000      20% /\n\
                   tmpfs      tmpfs       1000000        0   1000000       0% /dev\n";
        let d = parse_df(out).expect("parses");
        assert_eq!(d.disks.len(), 1);
        assert_eq!(d.disks[0].mount_point, "/");
        assert_eq!(d.total, 50_000_000 * 1024);
        assert_eq!(d.used, 10_000_000 * 1024);
    }

    #[test]
    fn df_without_root_orders_largest_first_and_sums() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted-on\n\
                   tank/a          1000  100       900      10% /a\n\
                   tank/b          9000  900      8100      10% /b\n";
        let d = parse_df(out).expect("parses");
        assert_eq!(d.total, 10_000 * 1024);
        assert_eq!(d.used, 1_000 * 1024);
        assert_eq!(d.disks.len(), 2);
        assert_eq!(d.disks[0].mount_point, "/b");
        assert_eq!(d.disks[1].mount_point, "/a");
    }

    #[test]
    fn df_with_no_rows_is_none() {
        assert!(parse_df("Filesystem 1024-blocks Used Available Capacity Mounted on\n").is_none());
        assert!(parse_df("").is_none());
    }

    #[test]
    fn net_dev_sums_all_interfaces() {
        let out = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:    1000      10    0    0    0     0          0         0     2000      20    0    0    0     0       0          0
  eth0:    5000      50    0    0    0     0          0         0     7000      70    0    0    0     0       0          0
";
        let n = parse_net_dev(out).expect("parses");
        assert_eq!(n.bytes_recv, 6000);
        assert_eq!(n.bytes_sent, 9000);
    }

    #[test]
    fn net_dev_headers_only_sums_to_zero() {
        // Header lines carry a ':' inside "Inter-|" — the parser must not
        // treat them as interface rows.
        let n = parse_net_dev("Inter-|   Receive\n face |bytes packets\n").unwrap();
        assert_eq!(n.bytes_recv, 0);
        assert_eq!(n.bytes_sent, 0);
    }
}
