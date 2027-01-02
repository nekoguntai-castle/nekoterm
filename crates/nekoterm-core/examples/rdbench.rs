//! Remote desktop (VNC / RDP) benchmark driver for measuring wire bytes, update rate,
//! CPU usage, and peak resident memory against a real server.
//!
//! Usage:
//!   cargo run --release -p nekoterm-core --features remote-desktop --example rdbench -- \
//!     <vnc|rdp> <host> <port> <width> <height> <seconds> [quality] [password]
//!
//! Optional flags (may appear anywhere after the binary name):
//!   --quality <lossless|high|medium|low>
//!   --password <password>
//!   --username <username>
//!   --self-signed
//!   --gfx
//!   --tls-only

use nekoterm_core::remote_desktop::{
    RdpSecurityMode, RemoteDesktopConfig, RemoteDesktopEvent, RemoteDesktopProtocol,
    RemoteDesktopSession, VncQuality,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
fn process_cpu_seconds() -> Option<f64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `getrusage` writes into a valid `rusage` struct for `RUSAGE_SELF`.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `getrusage` returned 0, so `usage` is initialized.
    let u = unsafe { usage.assume_init() };
    let user = u.ru_utime.tv_sec as f64 + u.ru_utime.tv_usec as f64 * 1e-6;
    let sys = u.ru_stime.tv_sec as f64 + u.ru_stime.tv_usec as f64 * 1e-6;
    Some(user + sys)
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_seconds() -> Option<f64> {
    None
}

#[cfg(target_os = "linux")]
fn peak_rss_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn peak_rss_kib() -> Option<u64> {
    None
}

struct Args {
    protocol: RemoteDesktopProtocol,
    host: String,
    port: u16,
    width: u16,
    height: u16,
    seconds: u64,
    quality: VncQuality,
    username: Option<String>,
    password: Option<Zeroizing<String>>,
    self_signed: bool,
    gfx: bool,
    tls_only: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut positional = Vec::new();
    let mut quality_flag: Option<VncQuality> = None;
    let mut password_flag: Option<String> = None;
    let mut username_flag: Option<String> = None;
    let mut self_signed = false;
    let mut gfx = false;
    let mut tls_only = false;

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--self-signed" {
            self_signed = true;
        } else if arg == "--gfx" {
            gfx = true;
        } else if arg == "--tls-only" {
            tls_only = true;
        } else if let Some(val) = arg.strip_prefix("--quality=") {
            quality_flag = Some(VncQuality::parse_lenient(val));
        } else if arg == "--quality" {
            let val = iter.next().ok_or("missing value for --quality")?;
            quality_flag = Some(VncQuality::parse_lenient(&val));
        } else if let Some(val) = arg.strip_prefix("--password=") {
            password_flag = Some(val.to_string());
        } else if arg == "--password" {
            let val = iter.next().ok_or("missing value for --password")?;
            password_flag = Some(val);
        } else if let Some(val) = arg.strip_prefix("--username=") {
            username_flag = Some(val.to_string());
        } else if arg == "--username" {
            let val = iter.next().ok_or("missing value for --username")?;
            username_flag = Some(val);
        } else if arg == "--help" || arg == "-h" {
            return Err("usage: rdbench <vnc|rdp> <host> <port> <width> <height> <seconds> [quality] [password] [--self-signed]".into());
        } else {
            positional.push(arg);
        }
    }

    if positional.len() < 6 {
        return Err(
            "usage: rdbench <vnc|rdp> <host> <port> <width> <height> <seconds> [quality] [password]"
                .into(),
        );
    }

    let protocol = match positional[0].to_ascii_lowercase().as_str() {
        "vnc" => RemoteDesktopProtocol::Vnc,
        "rdp" => RemoteDesktopProtocol::Rdp,
        other => return Err(format!("unknown protocol '{other}' (expected vnc or rdp)")),
    };
    let host = positional[1].clone();
    let port: u16 = positional[2]
        .parse()
        .map_err(|_| format!("invalid port '{}'", positional[2]))?;
    let width: u16 = positional[3]
        .parse()
        .map_err(|_| format!("invalid width '{}'", positional[3]))?;
    let height: u16 = positional[4]
        .parse()
        .map_err(|_| format!("invalid height '{}'", positional[4]))?;
    let seconds: u64 = positional[5]
        .parse()
        .map_err(|_| format!("invalid seconds '{}'", positional[5]))?;

    let quality = quality_flag
        .or_else(|| positional.get(6).map(|s| VncQuality::parse_lenient(s)))
        .unwrap_or(VncQuality::High);
    let password = password_flag
        .or_else(|| positional.get(7).cloned())
        .or_else(|| std::env::var("RDBENCH_PASSWORD").ok())
        .map(Zeroizing::new);

    Ok(Args {
        protocol,
        host,
        port,
        width,
        height,
        seconds: seconds.max(1),
        quality,
        username: username_flag,
        password,
        self_signed,
        gfx,
        tls_only,
    })
}

async fn start_counting_proxy(
    target_host: String,
    target_port: u16,
    rx_bytes: Arc<AtomicU64>,
    tx_bytes: Arc<AtomicU64>,
) -> std::io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let local_port = listener.local_addr()?.port();
    tokio::spawn(async move {
        let Ok((cli, _)) = listener.accept().await else {
            return;
        };
        let Ok(srv) = TcpStream::connect((target_host.as_str(), target_port)).await else {
            return;
        };
        let _ = cli.set_nodelay(true);
        let _ = srv.set_nodelay(true);
        let (mut cr, mut cw) = cli.into_split();
        let (mut sr, mut sw) = srv.into_split();

        let tx_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match cr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if sw.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let rx_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match sr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if cw.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let _ = tokio::join!(tx_task, rx_task);
    });
    Ok(local_port)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to build tokio runtime: {e}");
            std::process::exit(1);
        }
    };

    rt.block_on(async move {
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));

        let proxy_port = match start_counting_proxy(
            args.host.clone(),
            args.port,
            Arc::clone(&rx_bytes),
            Arc::clone(&tx_bytes),
        )
        .await
        {
            Ok(p) => p,
            Err(e) => {
                eprintln!("failed to start counting proxy: {e}");
                std::process::exit(1);
            }
        };

        let mut cfg = RemoteDesktopConfig {
            protocol: args.protocol,
            host: "127.0.0.1".into(),
            port: proxy_port,
            username: args.username,
            password: args.password,
            width: args.width,
            height: args.height,
            vnc_quality: args.quality,
            gfx: args.gfx,
            security_mode: if args.tls_only {
                RdpSecurityMode::TlsOnly
            } else {
                RdpSecurityMode::Auto
            },
            connect_timeout: Duration::from_secs(15),
            ..Default::default()
        };
        if args.self_signed {
            cfg.cert_verifier = Some(Arc::new(|_| Ok(())));
        }

        let start_wall = Instant::now();
        let start_cpu = process_cpu_seconds();

        let (session, mut ev_rx) = match RemoteDesktopSession::connect(cfg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("connect error: {e}");
                std::process::exit(1);
            }
        };

        let mut connected_at: Option<Instant> = None;
        let mut first_frame_at: Option<Instant> = None;
        let mut first_frame_rx: Option<u64> = None;
        let mut updates: u64 = 0;
        let mut resizes: u64 = 0;
        let mut fb_dims = (args.width, args.height);

        let run_dur = Duration::from_secs(args.seconds);
        let deadline = tokio::time::Instant::now() + run_dur;

        loop {
            match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
                Ok(Some(ev)) => match ev {
                    RemoteDesktopEvent::Connected {
                        desktop_name,
                        width,
                        height,
                        security,
                    } => {
                        connected_at = Some(Instant::now());
                        fb_dims = (width, height);
                        println!(
                            "connected: protocol={} quality={} desktop={:?} size={}x{} security={:?}",
                            args.protocol.label(),
                            args.quality.as_str(),
                            desktop_name,
                            width,
                            height,
                            security
                        );
                    }
                    RemoteDesktopEvent::FrameUpdated { .. } => {
                        updates += 1;
                        if first_frame_at.is_none() {
                            first_frame_at = Some(Instant::now());
                            first_frame_rx = Some(rx_bytes.load(Ordering::Relaxed));
                        }
                    }
                    RemoteDesktopEvent::Resized { width, height } => {
                        resizes += 1;
                        fb_dims = (width, height);
                    }
                    RemoteDesktopEvent::Disconnected(reason) => {
                        eprintln!("disconnected early: {reason}");
                        break;
                    }
                    _ => {}
                },
                Ok(None) => break,
                Err(_) => break,
            }
        }

        session.disconnect();
        let elapsed = start_wall.elapsed().as_secs_f64().max(1e-6);
        let end_cpu = process_cpu_seconds();
        let total_rx = rx_bytes.load(Ordering::Relaxed);
        let total_tx = tx_bytes.load(Ordering::Relaxed);
        let updates_per_s = updates as f64 / elapsed;
        let rx_kib = total_rx as f64 / 1024.0;
        let tx_kib = total_tx as f64 / 1024.0;
        let rx_mbps = (total_rx as f64 * 8.0) / (elapsed * 1_000_000.0);

        let connect_ms = connected_at.map(|t| t.duration_since(start_wall).as_secs_f64() * 1000.0);
        let first_frame_ms =
            first_frame_at.map(|t| t.duration_since(start_wall).as_secs_f64() * 1000.0);
        let first_frame_kib = first_frame_rx.map(|b| b as f64 / 1024.0);
        let cpu_pct = match (start_cpu, end_cpu) {
            (Some(s), Some(e)) => Some(((e - s).max(0.0) / elapsed) * 100.0),
            _ => None,
        };
        let vm_hwm_mib = peak_rss_kib().map(|k| k as f64 / 1024.0);

        println!(
            "result: size={}x{} elapsed={elapsed:.2}s updates={updates} ({updates_per_s:.1}/s) resizes={resizes}",
            fb_dims.0, fb_dims.1
        );
        println!(
            "first_frame: connect_ms={} first_frame_ms={} first_frame_rx_kib={}",
            connect_ms.map_or_else(|| "n/a".into(), |v| format!("{v:.1}")),
            first_frame_ms.map_or_else(|| "n/a".into(), |v| format!("{v:.1}")),
            first_frame_kib.map_or_else(|| "n/a".into(), |v| format!("{v:.1}")),
        );
        println!(
            "bytes: rx={total_rx} ({rx_kib:.1} KiB, {rx_mbps:.2} Mbit/s) tx={total_tx} ({tx_kib:.1} KiB)"
        );
        println!(
            "resources: cpu_pct={} vm_hwm_mib={}",
            cpu_pct.map_or_else(|| "n/a".into(), |v| format!("{v:.1}%")),
            vm_hwm_mib.map_or_else(|| "n/a".into(), |v| format!("{v:.1}")),
        );
    });
}
