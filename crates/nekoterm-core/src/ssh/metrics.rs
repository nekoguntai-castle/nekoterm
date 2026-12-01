//! Lightweight, opt-in Linux `/proc` + `df` resource probe over SSH exec.
//!
//! Runs a single read-only command (`PROBE_CMD`) capped at 4 KiB output and parses CPU delta %,
//! RAM used/total, 1-minute load average, and root filesystem disk usage %. Non-Linux or
//! `/proc`-less hosts return `ProbeError::Unsupported` so callers can cleanly disable polling.

use super::SshConnection;
use super::error::SshError;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// Maximum bytes read from the remote probe stdout.
pub const MAX_PROBE_BYTES: usize = 4096;

/// Timeout for a single SSH metrics probe.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Read-only Linux probe command. Emits structured markers so non-Linux or missing `/proc`
/// hosts are detected unambiguously.
pub const PROBE_CMD: &str = "sh -c 'if [ ! -r /proc/loadavg ] || [ ! -r /proc/stat ] || [ ! -r /proc/meminfo ]; then printf \"NEKO_UNSUPPORTED\\n\"; exit 0; fi; printf \"LOAD \"; cat /proc/loadavg; head -n1 /proc/stat; grep -E \"^(MemTotal|MemAvailable|MemFree|Buffers|Cached):\" /proc/meminfo; printf \"DISK \"; df -Pk / 2>/dev/null | tail -n1'";

/// Raw cumulative CPU counters from `/proc/stat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuSample {
    pub total: u64,
    pub idle: u64,
}

/// Parsed server resource snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ServerMetrics {
    pub cpu_pct: Option<f32>,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub load_1m: f32,
    pub disk_used_pct: Option<u8>,
}

/// Result of parsing a single probe response (carries the raw `CpuSample` for the next delta).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeReading {
    pub metrics: ServerMetrics,
    pub cpu_sample: CpuSample,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    Unsupported,
    Malformed(String),
    Ssh(String),
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeError::Unsupported => write!(f, "remote host does not expose Linux /proc metrics"),
            ProbeError::Malformed(why) => write!(f, "malformed probe output: {why}"),
            ProbeError::Ssh(why) => write!(f, "SSH probe error: {why}"),
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<SshError> for ProbeError {
    fn from(e: SshError) -> Self {
        ProbeError::Ssh(e.to_string())
    }
}

/// Compute delta CPU usage percentage in `0.0..=100.0` between two `/proc/stat` snapshots.
pub fn cpu_delta_pct(prev: CpuSample, cur: CpuSample) -> Option<f32> {
    let d_total = cur.total.checked_sub(prev.total)?;
    let d_idle = cur.idle.checked_sub(prev.idle)?;
    if d_total == 0 {
        return None;
    }
    let busy = d_total.saturating_sub(d_idle);
    let pct = (busy as f64 / d_total as f64) * 100.0;
    Some((pct as f32).clamp(0.0, 100.0))
}

fn parse_proc_stat_cpu(line: &str) -> Option<CpuSample> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let mut nums = [0u64; 8];
    let mut count = 0usize;
    for (slot, tok) in nums.iter_mut().zip(parts) {
        *slot = tok.parse::<u64>().ok()?;
        count += 1;
    }
    if count < 4 {
        return None;
    }
    let total: u64 = nums[..count]
        .iter()
        .copied()
        .fold(0u64, u64::saturating_add);
    let idle = nums[3].saturating_add(if count >= 5 { nums[4] } else { 0 });
    Some(CpuSample { total, idle })
}

fn parse_meminfo_kb(line: &str) -> Option<u64> {
    let mut parts = line.split_whitespace();
    let _key = parts.next()?;
    parts.next()?.parse::<u64>().ok()
}

fn parse_df_pct(line: &str) -> Option<u8> {
    // `df -Pk /` line: Filesystem 1024-blocks Used Available Capacity% Mounted on
    for tok in line.split_whitespace().rev() {
        if let Some(num) = tok.strip_suffix('%')
            && let Ok(v) = num.parse::<u16>()
        {
            return Some(v.min(100) as u8);
        }
    }
    None
}

/// Parse the output of [`PROBE_CMD`] into [`ProbeReading`].
pub fn parse_probe(output: &str, prev_cpu: Option<CpuSample>) -> Result<ProbeReading, ProbeError> {
    let mut load_1m: Option<f32> = None;
    let mut cpu_sample: Option<CpuSample> = None;
    let mut mem_total_kb: Option<u64> = None;
    let mut mem_avail_kb: Option<u64> = None;
    let mut mem_free_kb: Option<u64> = None;
    let mut buffers_kb: Option<u64> = None;
    let mut cached_kb: Option<u64> = None;
    let mut disk_used_pct: Option<u8> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "NEKO_UNSUPPORTED" {
            return Err(ProbeError::Unsupported);
        }
        if let Some(rest) = line.strip_prefix("LOAD ") {
            load_1m = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0);
        } else if line.starts_with("cpu ") {
            cpu_sample = parse_proc_stat_cpu(line);
        } else if line.starts_with("MemTotal:") {
            mem_total_kb = parse_meminfo_kb(line);
        } else if line.starts_with("MemAvailable:") {
            mem_avail_kb = parse_meminfo_kb(line);
        } else if line.starts_with("MemFree:") {
            mem_free_kb = parse_meminfo_kb(line);
        } else if line.starts_with("Buffers:") {
            buffers_kb = parse_meminfo_kb(line);
        } else if line.starts_with("Cached:") {
            cached_kb = parse_meminfo_kb(line);
        } else if let Some(rest) = line.strip_prefix("DISK ") {
            disk_used_pct = parse_df_pct(rest);
        }
    }

    let load_1m = load_1m.ok_or_else(|| ProbeError::Malformed("missing loadavg".into()))?;
    let cpu_sample =
        cpu_sample.ok_or_else(|| ProbeError::Malformed("missing /proc/stat".into()))?;
    let total_kb = mem_total_kb.ok_or_else(|| ProbeError::Malformed("missing MemTotal".into()))?;
    let avail_kb = match mem_avail_kb {
        Some(avail) => avail,
        None => mem_free_kb
            .unwrap_or(0)
            .saturating_add(buffers_kb.unwrap_or(0))
            .saturating_add(cached_kb.unwrap_or(0)),
    }
    .min(total_kb);
    let used_kb = total_kb.saturating_sub(avail_kb);

    let cpu_pct = prev_cpu.and_then(|prev| cpu_delta_pct(prev, cpu_sample));
    Ok(ProbeReading {
        metrics: ServerMetrics {
            cpu_pct,
            mem_used_mb: used_kb / 1024,
            mem_total_mb: total_kb / 1024,
            load_1m,
            disk_used_pct,
        },
        cpu_sample,
    })
}

/// Format [`ServerMetrics`] for the compact 20px SSH resource strip.
pub fn format_strip(m: &ServerMetrics) -> String {
    let cpu = match m.cpu_pct {
        Some(pct) => format!("CPU {:.0}%", pct),
        None => "CPU --".to_string(),
    };
    let ram = if m.mem_total_mb >= 1024 {
        format!(
            "RAM {:.1}/{:.0} GB",
            m.mem_used_mb as f64 / 1024.0,
            m.mem_total_mb as f64 / 1024.0
        )
    } else {
        format!("RAM {}/{} MB", m.mem_used_mb, m.mem_total_mb)
    };
    let load = format!("Load {:.2}", m.load_1m);
    match m.disk_used_pct {
        Some(d) => format!("{cpu} \u{b7} {ram} \u{b7} {load} \u{b7} Disk {d}%"),
        None => format!("{cpu} \u{b7} {ram} \u{b7} {load}"),
    }
}

/// Run one bounded read-only probe over `conn`.
pub async fn probe_connection(
    conn: &SshConnection,
    prev_cpu: Option<CpuSample>,
) -> Result<ProbeReading, ProbeError> {
    if conn.is_closed() {
        return Err(ProbeError::Ssh("connection closed".into()));
    }
    let out = tokio::time::timeout(PROBE_TIMEOUT, async {
        let mut ch = conn.open_session_channel().await?;
        ch.exec(PROBE_CMD).await?;

        let mut io = ch.into_stream();
        let mut out = Vec::with_capacity(512);
        let mut buf = [0u8; 512];
        loop {
            let n = io
                .read(&mut buf)
                .await
                .map_err(|e| SshError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            let take = n.min(MAX_PROBE_BYTES.saturating_sub(out.len()));
            out.extend_from_slice(&buf[..take]);
            if out.len() >= MAX_PROBE_BYTES {
                break;
            }
        }
        Ok::<_, SshError>(out)
    })
    .await
    .map_err(|_| ProbeError::Ssh("probe timeout".into()))??;

    let text = String::from_utf8_lossy(&out);
    parse_probe(&text, prev_cpu)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_and_df_with_delta_cpu() {
        let sample1 = "\
LOAD 0.42 0.31 0.25 1/240 12345
cpu  1000 100 500 8000 200 0 200 0 0 0
MemTotal:       16384000 kB
MemAvailable:   13107200 kB
DISK /dev/sda1       50000000 24000000  26000000      48% /
";
        let r1 = parse_probe(sample1, None).expect("sample 1");
        assert_eq!(r1.metrics.cpu_pct, None);
        assert_eq!(r1.metrics.mem_total_mb, 16000);
        assert_eq!(r1.metrics.mem_used_mb, 3200);
        assert!((r1.metrics.load_1m - 0.42).abs() < 0.001);
        assert_eq!(r1.metrics.disk_used_pct, Some(48));
        assert_eq!(
            r1.cpu_sample,
            CpuSample {
                total: 10000,
                idle: 8200
            }
        );

        // Second sample: +200 total, +100 idle => 50% busy.
        let sample2 = "\
LOAD 0.50 0.35 0.28 2/240 12399
cpu  1100 100 500 8100 200 0 200 0 0 0
MemTotal:       16384000 kB
MemAvailable:   13107200 kB
DISK /dev/sda1       50000000 24000000  26000000      48% /
";
        let r2 = parse_probe(sample2, Some(r1.cpu_sample)).expect("sample 2");
        let cpu = r2.metrics.cpu_pct.expect("delta cpu");
        assert!((cpu - 50.0).abs() < 0.01, "got {cpu}");
        assert_eq!(
            format_strip(&r2.metrics),
            "CPU 50% \u{b7} RAM 3.1/16 GB \u{b7} Load 0.50 \u{b7} Disk 48%"
        );
    }

    #[test]
    fn non_linux_or_missing_proc_returns_unsupported() {
        assert_eq!(
            parse_probe("NEKO_UNSUPPORTED\n", None),
            Err(ProbeError::Unsupported)
        );
    }

    #[test]
    fn malformed_or_partial_output_is_rejected_without_panic() {
        assert!(matches!(
            parse_probe("", None),
            Err(ProbeError::Malformed(_))
        ));
        assert!(matches!(
            parse_probe("LOAD not_a_float\ncpu 1 2 3\n", None),
            Err(ProbeError::Malformed(_))
        ));
        // Missing disk line still succeeds with disk_used_pct = None.
        let no_disk = "\
LOAD 1.25 1.00 0.80 1/100 1
cpu  100 0 0 900 0 0 0 0
MemTotal:       2048000 kB
MemAvailable:   1024000 kB
";
        let r = parse_probe(no_disk, None).expect("without disk");
        assert_eq!(r.metrics.disk_used_pct, None);
        assert_eq!(r.metrics.mem_used_mb, 1000);
        assert_eq!(r.metrics.mem_total_mb, 2000);
    }

    #[test]
    fn falls_back_to_memfree_buffers_cached_when_memavailable_absent() {
        let legacy = "\
LOAD 0.15 0.10 0.05 1/100 1
cpu  100 0 0 900 0 0 0 0
MemTotal:       4096000 kB
MemFree:        1024000 kB
Buffers:         512000 kB
Cached:         1536000 kB
";
        let r = parse_probe(legacy, None).expect("legacy kernel meminfo");
        assert_eq!(r.metrics.mem_total_mb, 4000);
        // Available = 1024000 + 512000 + 1536000 = 3072000 kB => used = 1024000 kB = 1000 MB.
        assert_eq!(r.metrics.mem_used_mb, 1000);
    }
}
