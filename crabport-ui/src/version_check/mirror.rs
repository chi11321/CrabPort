//! Parallel speed benchmark for direct GitHub and common GitHub release proxy accelerators.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tracing::debug;

use super::USER_AGENT;

/// Sample size requested from each candidate during benchmarking (128 KiB).
const PROBE_BYTES: usize = 128 * 1024;
/// Per-candidate network timeout during benchmarking.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Overall wall-clock budget for collecting benchmark responses so a blackholed mirror never stalls.
const BENCHMARK_DEADLINE: Duration = Duration::from_millis(4_500);
/// If Direct GitHub is within this ratio of the fastest proxy (or faster than 6 MB/s), prefer Direct.
const DIRECT_PREFERENCE_RATIO: f64 = 0.85;
const DIRECT_FAST_ENOUGH_BPS: u64 = 6 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct MirrorSpec {
    name: &'static str,
    /// Prefix prepended to the original GitHub URL, or `None` for direct GitHub.
    prefix: Option<&'static str>,
}

const MIRRORS: &[MirrorSpec] = &[
    MirrorSpec {
        name: "GitHub",
        prefix: None,
    },
    MirrorSpec {
        name: "gh-proxy.org",
        prefix: Some("https://gh-proxy.org/"),
    },
    MirrorSpec {
        name: "hk.gh-proxy.org",
        prefix: Some("https://hk.gh-proxy.org/"),
    },
    MirrorSpec {
        name: "cdn.gh-proxy.org",
        prefix: Some("https://cdn.gh-proxy.org/"),
    },
    MirrorSpec {
        name: "ghfast.top",
        prefix: Some("https://ghfast.top/"),
    },
    MirrorSpec {
        name: "ghproxy.net",
        prefix: Some("https://ghproxy.net/"),
    },
];

/// A benchmarked download candidate ordered from fastest to slowest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedMirror {
    pub name: &'static str,
    pub url: String,
    pub is_direct: bool,
    /// Measured throughput during the range probe (bytes/sec), or `0` for unbenchmarked fallback.
    pub probe_bps: u64,
}

fn build_candidate_url(spec: MirrorSpec, direct_url: &str) -> String {
    match spec.prefix {
        Some(prefix) => format!("{prefix}{direct_url}"),
        None => direct_url.to_owned(),
    }
}

/// Benchmarks direct GitHub and common GitHub proxy mirrors in parallel by fetching a 128 KiB
/// `Range` slice of `direct_url`, returning working candidates ordered from fastest to slowest
/// (always ensuring direct GitHub is present as a final fallback).
pub fn benchmark_mirrors(
    direct_url: &str,
    expected_size: u64,
    cancelled: &Arc<AtomicBool>,
) -> Result<Vec<RankedMirror>, String> {
    let (tx, rx) = mpsc::channel::<Option<RankedMirror>>();
    let total_candidates = MIRRORS.len();

    for &spec in MIRRORS {
        let url = build_candidate_url(spec, direct_url);
        let tx = tx.clone();
        let cancel = Arc::clone(cancelled);
        let _ = std::thread::Builder::new()
            .name(format!("crabport-mirror-probe-{}", spec.name))
            .spawn(move || {
                let res = probe_single_mirror(spec, url, expected_size, &cancel);
                let _ = tx.send(res);
            });
    }
    drop(tx);

    let deadline = Instant::now() + BENCHMARK_DEADLINE;
    let mut results = Vec::with_capacity(total_candidates);
    let mut completed = 0usize;

    while completed < total_candidates {
        if cancelled.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let wait = (deadline - now).min(Duration::from_millis(80));
        match rx.recv_timeout(wait) {
            Ok(Some(ranked)) => {
                completed += 1;
                results.push(ranked);
            }
            Ok(None) => {
                completed += 1;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }

    Ok(rank_results(results, direct_url))
}

fn rank_results(mut results: Vec<RankedMirror>, direct_url: &str) -> Vec<RankedMirror> {
    results.sort_by_key(|a| std::cmp::Reverse(a.probe_bps));

    // Slightly favor direct GitHub when it is already fast or close to the top proxy,
    // avoiding unnecessary third-party hops when the user has fast direct/VPN access.
    if let Some(direct_idx) = results.iter().position(|r| r.is_direct)
        && direct_idx > 0
        && let Some(top) = results.first()
    {
        let direct_bps = results[direct_idx].probe_bps;
        if direct_bps >= DIRECT_FAST_ENOUGH_BPS
            || (direct_bps as f64) >= (top.probe_bps as f64) * DIRECT_PREFERENCE_RATIO
        {
            let direct = results.remove(direct_idx);
            results.insert(0, direct);
        }
    }

    // Always keep direct GitHub as a final fallback if its probe timed out or failed transiently.
    if !results.iter().any(|r| r.is_direct) {
        results.push(RankedMirror {
            name: "GitHub",
            url: direct_url.to_owned(),
            is_direct: true,
            probe_bps: 0,
        });
    }
    results
}

fn probe_single_mirror(
    spec: MirrorSpec,
    url: String,
    expected_size: u64,
    cancelled: &AtomicBool,
) -> Option<RankedMirror> {
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let start = Instant::now();
    let range_end = if expected_size > 0 {
        (PROBE_BYTES as u64).min(expected_size).saturating_sub(1)
    } else {
        (PROBE_BYTES - 1) as u64
    };

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(PROBE_TIMEOUT))
        .max_redirects(6)
        .http_status_as_error(false)
        .build()
        .into();

    let mut resp = match agent
        .get(&url)
        .header("User-Agent", USER_AGENT)
        .header("Range", format!("bytes=0-{range_end}"))
        .call()
    {
        Ok(r) => r,
        Err(e) => {
            debug!("updater: mirror probe {} failed: {e}", spec.name);
            return None;
        }
    };

    let status = resp.status().as_u16();
    if status != 206 && status != 200 {
        debug!("updater: mirror probe {} returned HTTP {status}", spec.name);
        return None;
    }

    // Reject HTML/JSON/text error or interstitial pages returned with HTTP 200 by broken proxies.
    if let Some(ct) = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
    {
        let ct_low = ct.to_ascii_lowercase();
        if ct_low.contains("text/html")
            || ct_low.contains("text/plain")
            || ct_low.contains("application/json")
        {
            debug!(
                "updater: mirror probe {} rejected content-type {ct}",
                spec.name
            );
            return None;
        }
    }

    // Validate expected file size when reported by headers.
    if expected_size > 0 {
        if status == 206 {
            if let Some(cr) = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                && let Some(total) = cr
                    .rsplit('/')
                    .next()
                    .and_then(|s| s.trim().parse::<u64>().ok())
                && total != expected_size
            {
                return None;
            }
        } else if let Some(cl) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            && let Ok(len) = cl.trim().parse::<u64>()
            && len != expected_size
        {
            return None;
        }
    }

    let target_read = if expected_size > 0 {
        (PROBE_BYTES as u64).min(expected_size) as usize
    } else {
        PROBE_BYTES
    };
    let mut reader = resp.body_mut().as_reader();
    let mut buf = [0u8; 16 * 1024];
    let mut read_total = 0usize;
    while read_total < target_read {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let want = (target_read - read_total).min(buf.len());
        match reader.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(_) => return None,
        }
    }

    if read_total == 0 {
        return None;
    }

    let elapsed_secs = start.elapsed().as_secs_f64().max(0.005);
    let probe_bps = (read_total as f64 / elapsed_secs) as u64;
    debug!(
        "updater: mirror probe {} ok ({:.2} MB/s)",
        spec.name,
        probe_bps as f64 / 1_048_576.0
    );
    Some(RankedMirror {
        name: spec.name,
        url,
        is_direct: spec.prefix.is_none(),
        probe_bps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_fastest_proxy_when_direct_is_much_slower() {
        let direct = "https://github.com/chi11321/CrabPort/releases/download/v0.2.0/a.dmg";
        let ranked = rank_results(
            vec![
                RankedMirror {
                    name: "GitHub",
                    url: direct.into(),
                    is_direct: true,
                    probe_bps: 300_000,
                },
                RankedMirror {
                    name: "gh-proxy.org",
                    url: format!("https://gh-proxy.org/{direct}"),
                    is_direct: false,
                    probe_bps: 4_500_000,
                },
            ],
            direct,
        );
        assert_eq!(ranked[0].name, "gh-proxy.org");
        assert_eq!(ranked[1].name, "GitHub");
    }

    #[test]
    fn prefers_direct_when_direct_is_fast_or_close() {
        let direct = "https://github.com/chi11321/CrabPort/releases/download/v0.2.0/a.dmg";
        let ranked = rank_results(
            vec![
                RankedMirror {
                    name: "GitHub",
                    url: direct.into(),
                    is_direct: true,
                    probe_bps: 7_000_000,
                },
                RankedMirror {
                    name: "ghfast.top",
                    url: format!("https://ghfast.top/{direct}"),
                    is_direct: false,
                    probe_bps: 8_000_000,
                },
            ],
            direct,
        );
        assert_eq!(ranked[0].name, "GitHub");
    }

    #[test]
    fn appends_direct_fallback_when_all_probes_fail() {
        let direct = "https://github.com/chi11321/CrabPort/releases/download/v0.2.0/a.dmg";
        let ranked = rank_results(Vec::new(), direct);
        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].is_direct);
        assert_eq!(ranked[0].url, direct);
    }
}
