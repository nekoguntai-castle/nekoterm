//! `nekoterm --selftest <dir>`: drives the real window through a scripted
//! shell session and writes timing / memory numbers to `<dir>/result.json`.

use crate::root::Root;
use crate::snapshot::screen_text;
use crate::stats;
use crate::view::TerminalView;
use gpui::{App, AsyncApp, Entity};
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FLOOD_BYTES: usize = 50 * 1024 * 1024;
const FLOOD_LINE: &str =
    "NekoTerm flood line 0000000000 the quick brown fox jumps over the lazy dog 0123456789\n";

const STEP1: &str = concat!(
    r"printf '\033[1mbold\033[0m \033[3mitalic\033[0m \033[4munderline\033[0m \033[7minverse\033[0m \033[9mstrike\033[0m \033[2mdim\033[0m\n'; ",
    r"printf '\033[31mred \033[32mgreen \033[33myellow \033[34mblue \033[35mmagenta \033[36mcyan\033[0m \033[91mbright-red \033[92mbright-green\033[0m\n'; ",
    r"printf '\033[38;5;208m256-orange\033[0m \033[48;5;21m\033[97m bg-256-blue \033[0m \033[1;31;47m bold-red-on-white \033[0m\n'; ",
    r#"for i in $(seq 0 4 255); do printf "\033[48;2;%d;%d;%dm " $i $((255-i)) 128; done; printf '\033[0m truecolor\n'; "#,
    r"printf 'CJK: \343\201\223\343\202\223\343\201\253\343\201\241\343\201\257 \346\227\245\346\234\254\350\252\236 \346\274\242\345\255\227 \355\225\234\352\265\255\354\226\264 wide|\n'; ",
    "echo STEP1_$((1+1))\r"
);

fn read_text(v: &Entity<TerminalView>, cx: &AsyncApp) -> String {
    v.read_with(cx, |v, _| {
        v.terminal()
            .map(|t| screen_text(&t.term.lock()))
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

async fn wait_for(
    v: &Entity<TerminalView>,
    marker: &str,
    timeout: Duration,
    cx: &mut AsyncApp,
) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if read_text(v, cx).contains(marker) {
            return true;
        }
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    false
}

fn parsed_bytes(v: &Entity<TerminalView>, cx: &AsyncApp) -> u64 {
    v.read_with(cx, |v, _| {
        v.terminal()
            .map_or(0, |t| t.shared.bytes.load(Ordering::Relaxed))
    })
    .unwrap_or(0)
}

fn last_parse_ns(v: &Entity<TerminalView>, cx: &AsyncApp) -> u64 {
    v.read_with(cx, |v, _| {
        v.terminal()
            .map_or(0, |t| t.shared.last_parse_ns.load(Ordering::Relaxed))
    })
    .unwrap_or(0)
}

fn lock_wait_ns(v: &Entity<TerminalView>, cx: &AsyncApp) -> u64 {
    v.read_with(cx, |v, _| {
        v.terminal()
            .map_or(0, |t| t.shared.lock_wait_ns.load(Ordering::Relaxed))
    })
    .unwrap_or(0)
}

/// A path as text for a shell command line. On Windows: no verbatim (`\\?\`) prefix and forward
/// slashes, which PowerShell, cmd's file APIs and POSIX shells (Git Bash) all accept, and which
/// cannot be mistaken for an escape. Elsewhere the path is unchanged (a backslash is a legal
/// file name character there). `windows` selects the rule so both can be tested on any host.
fn shell_path_for(p: &str, windows: bool) -> String {
    if !windows {
        return p.to_string();
    }
    let p = if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix(r"\\.\")) {
        rest.to_string()
    } else {
        p.to_string()
    };
    p.replace('\\', "/")
}

fn shell_path(p: &str) -> String {
    shell_path_for(p, cfg!(windows))
}

fn generate_flood(path: &Path) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(path)?);
    let mut written = 0usize;
    let mut n = 0u64;
    while written < FLOOD_BYTES {
        let line = FLOOD_LINE.replacen("0000000000", &format!("{n:010}"), 1);
        f.write_all(line.as_bytes())?;
        written += line.len();
        n += 1;
    }
    f.flush()
}

pub fn start(root: Entity<Root>, dir: PathBuf, failed: Arc<AtomicBool>, cx: &mut App) {
    cx.spawn(async move |cx| {
        let outcome = run(&root, &dir, cx).await;
        if let Err(e) = outcome {
            eprintln!("nekoterm selftest failed: {e}");
            let _ = std::fs::write(dir.join("result.json"), json!({"error": e}).to_string());
            failed.store(true, Ordering::SeqCst);
        }
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}

async fn run(root: &Entity<Root>, dir: &Path, cx: &mut AsyncApp) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    // `absolute`, not `canonicalize`: on Windows the latter yields a `\\?\` verbatim path that
    // Git Bash's `cat` cannot open.
    let dir = &std::path::absolute(dir)
        .map_err(|e| format!("absolute path of {}: {e}", dir.display()))?;
    let view = loop {
        if let Ok(Some(v)) = root.read_with(cx, |r, cx| r.active_view(cx)) {
            break v;
        }
        cx.background_executor()
            .timer(Duration::from_millis(20))
            .await;
    };
    // Wait for the first painted frame.
    let end = Instant::now() + Duration::from_secs(20);
    while stats::frames() == 0 {
        if Instant::now() > end {
            return Err("no frame painted within 20s".into());
        }
        cx.background_executor()
            .timer(Duration::from_millis(20))
            .await;
    }
    let first_paint_ms = stats::first_paint_ms();

    // `NEKOTERM_SELFTEST_TELNET=1` with `nekoterm telnet host:port`: the same run over a telnet tab to
    // `scripts/telnet_flood_server.py` (which sends the flood after the first byte it receives and
    // echoes every byte after that), so the flood goes through the unified session path.
    let telnet = std::env::var_os("NEKOTERM_SELFTEST_TELNET").is_some();

    // Step 1: coloured text, CJK, truecolor.
    cx.background_executor()
        .timer(Duration::from_millis(500))
        .await;
    if telnet {
        // Wait for the connection (the flood server accepts and waits).
        cx.background_executor()
            .timer(Duration::from_millis(1500))
            .await;
    } else {
        let _ = view.read_with(cx, |v, _| v.send(STEP1.as_bytes()));
        if !wait_for(&view, "STEP1_2", Duration::from_secs(20), cx).await {
            return Err("step 1 output never appeared".into());
        }
    }
    cx.background_executor()
        .timer(Duration::from_millis(800))
        .await;
    let _ = std::fs::write(dir.join("step1.ready"), b"ok");
    if dir.join("wait-screenshot").exists() {
        let end = Instant::now() + Duration::from_secs(15);
        while !dir.join("screenshot.taken").exists() && Instant::now() < end {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
        }
    }

    // Step 2: flood.
    let flood = dir.join("flood.txt");
    if !telnet {
        generate_flood(&flood).map_err(|e| format!("generate flood file: {e}"))?;
    }
    let size = if telnet {
        FLOOD_BYTES as u64
    } else {
        std::fs::metadata(&flood).map(|m| m.len()).unwrap_or(0)
    };
    let (bytes0, parse0) = view
        .read_with(cx, |v, _| {
            v.terminal()
                .map(|t| {
                    (
                        t.shared.bytes.load(Ordering::Relaxed),
                        t.shared.parse_ns.load(Ordering::Relaxed),
                    )
                })
                .unwrap_or((0, 0))
        })
        .unwrap_or((0, 0));
    let lock_wait0 = lock_wait_ns(&view, cx);
    let frames0 = stats::frames();
    let cpu0 = stats::cpu_seconds();
    let threads0 = stats::thread_cpu();
    let t0 = Instant::now();
    let cmd = if telnet {
        "go\r".to_string()
    } else {
        format!(
            "cat '{}'; echo FLOOD_$((40+2))\r",
            shell_path(&flood.to_string_lossy())
        )
    };
    let _ = view.read_with(cx, |v, _| v.send(cmd.as_bytes()));
    let done = wait_for(&view, "FLOOD_42", Duration::from_secs(180), cx).await;
    let flood_wall = t0.elapsed();
    // How long after the parser finished the last batch the next frame started painting.
    let last_parse = view
        .read_with(cx, |v, _| {
            v.terminal()
                .map_or(0, |t| t.shared.last_parse_ns.load(Ordering::Relaxed))
        })
        .unwrap_or(0);
    let t_done = Instant::now();
    while stats::last_paint_ns() <= last_parse && t_done.elapsed() < Duration::from_secs(3) {
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    let final_frame_ms = if stats::last_paint_ns() > last_parse {
        (stats::last_paint_ns() - last_parse) as f64 / 1e6
    } else {
        -1.0
    };
    let frames_flood = stats::frames() - frames0;
    let cpu_flood = stats::cpu_seconds() - cpu0;
    let (cpu_groups, cpu_names) = stats::cpu_delta(&threads0, &stats::thread_cpu());
    let (bytes1, parse1) = view
        .read_with(cx, |v, _| {
            v.terminal()
                .map(|t| {
                    (
                        t.shared.bytes.load(Ordering::Relaxed),
                        t.shared.parse_ns.load(Ordering::Relaxed),
                    )
                })
                .unwrap_or((0, 0))
        })
        .unwrap_or((0, 0));
    let lock_wait1 = lock_wait_ns(&view, cx);
    let _ = std::fs::remove_file(&flood);
    if !done {
        return Err("flood did not finish within 180s".into());
    }
    let parsed = bytes1 - bytes0;
    if parsed < size {
        return Err(format!("flood parsed only {parsed} of {size} bytes"));
    }
    let parse_s = (parse1 - parse0) as f64 / 1e9;
    let lock_wait_s = lock_wait1.saturating_sub(lock_wait0) as f64 / 1e9;

    // Step 3: back to idle.
    cx.background_executor()
        .timer(Duration::from_millis(1500))
        .await;
    let rss_idle_kib = stats::proc_status_kib("VmRSS:");
    let idle_frames0 = stats::frames();
    let idle_cpu0 = stats::cpu_seconds();
    cx.background_executor().timer(Duration::from_secs(3)).await;
    let idle_frames = stats::frames() - idle_frames0;
    let idle_cpu = stats::cpu_seconds() - idle_cpu0;

    // Step 4: keystroke latency: from writing a character to the next painted frame, and to the parser having seen it.
    let mut to_frame = Vec::new();
    let mut to_parsed = Vec::new();
    for _ in 0..12 {
        cx.background_executor()
            .timer(Duration::from_millis(300))
            .await;
        let bytes_before = parsed_bytes(&view, cx);
        // Timing comes from timestamps taken where the events happen (this write, the end of the
        // parser's batch, the start of the next paint), all on `stats::now_ns`. The loop below
        // only waits; its own wake-up jitter does not enter the numbers.
        let t_write = stats::now_ns();
        let _ = view.read_with(cx, |v, _| v.send(b"x"));
        let t = Instant::now();
        let (mut parsed, mut framed) = (None, None);
        while t.elapsed() < Duration::from_secs(2) && framed.is_none() {
            if parsed.is_none() && parsed_bytes(&view, cx) > bytes_before {
                let parse_ns = last_parse_ns(&view, cx);
                if parse_ns >= t_write {
                    parsed = Some(parse_ns);
                }
            }
            let paint_ns = stats::last_paint_ns();
            if let Some(parse_ns) = parsed
                && paint_ns > parse_ns
            {
                framed = Some(paint_ns);
            }
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
        }
        let ms = |ns: u64| ns.saturating_sub(t_write) as f64 / 1e6;
        let (parsed, framed) = (parsed.map(ms), framed.map(ms));
        to_parsed.extend(parsed);
        to_frame.extend(framed);
        let _ = view.read_with(cx, |v, _| v.send(b"\x7f"));
    }
    let median = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.total_cmp(b));
        v.get(v.len() / 2).copied().unwrap_or(-1.0)
    };
    let max = |v: &[f64]| v.iter().copied().fold(-1.0, f64::max);

    let result = json!({
        "note": "software rendering (lavapipe) under Xvfb; numbers are not representative of a GPU",
        "time_to_first_frame_ms": first_paint_ms,
        "flood_file_bytes": size,
        "flood_bytes_parsed": parsed,
        "flood_wall_seconds": flood_wall.as_secs_f64(),
        "flood_mb_per_s_wall": parsed as f64 / 1e6 / flood_wall.as_secs_f64(),
        "flood_parser_seconds": parse_s,
        "flood_mb_per_s_parser_only": if parse_s > 0.0 { parsed as f64 / 1e6 / parse_s } else { 0.0 },
        "frames_during_flood": frames_flood,
        "last_parse_to_next_frame_ms": final_frame_ms,
        "flood_lock_wait_seconds": lock_wait_s,
        "keystroke_to_parsed_ms_median": median(&mut to_parsed),
        "keystroke_to_frame_ms_median": median(&mut to_frame),
        "keystroke_to_frame_ms_max": max(&to_frame),
        "keystroke_samples": to_frame.len(),
        "flood_cpu_seconds": cpu_flood,
        "flood_cpu_by_group_seconds": cpu_groups,
        "flood_cpu_by_thread_name_seconds": cpu_names,
        "peak_rss_kib": stats::proc_status_kib("VmHWM:"),
        "rss_after_idle_kib": rss_idle_kib,
        "total_cpu_seconds": stats::cpu_seconds(),
        "idle_seconds": 3,
        "frames_during_idle": idle_frames,
        "idle_cpu_seconds": idle_cpu,
    });
    let text = serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("result.json"), text).map_err(|e| format!("write result.json: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::shell_path_for;

    #[test]
    fn windows_paths_lose_the_verbatim_prefix_and_use_forward_slashes() {
        assert_eq!(
            shell_path_for(r"\\?\C:\Users\me\out\flood.txt", true),
            "C:/Users/me/out/flood.txt"
        );
        assert_eq!(
            shell_path_for(r"C:\Users\me\out\flood.txt", true),
            "C:/Users/me/out/flood.txt"
        );
        assert_eq!(
            shell_path_for(r"\\?\UNC\host\share\flood.txt", true),
            "//host/share/flood.txt"
        );
        assert_eq!(
            shell_path_for(r"\\host\share\flood.txt", true),
            "//host/share/flood.txt"
        );
        assert_eq!(
            shell_path_for(r"C:\Program Files\x y\flood.txt", true),
            "C:/Program Files/x y/flood.txt"
        );
    }

    #[test]
    fn other_hosts_keep_the_path_as_is() {
        assert_eq!(
            shell_path_for("/tmp/out/flood.txt", false),
            "/tmp/out/flood.txt"
        );
        assert_eq!(
            shell_path_for(r"/tmp/a\b/flood.txt", false),
            r"/tmp/a\b/flood.txt"
        );
    }
}
