//! A VNC (RFB) server's bytes, from the version line on: security-type negotiation, VNC
//! authentication, ServerInit, then the message loop with every encoding the client decodes. The
//! fuzz input is the whole server side; the client's writes go nowhere. The first byte picks
//! whether a password is configured and a view-only client. Checked: no panic, no hang (the run
//! ends when the input ends), bounded memory (framebuffer and decoder budgets).

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::remote_desktop::vnc::run_on_stream;
use nekoterm_core::remote_desktop::{Framebuffer, RemoteDesktopConfig, VncQuality};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use tokio::io::BufReader;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut cfg = RemoteDesktopConfig::default();
    cfg.connect_timeout = std::time::Duration::from_secs(5);
    if mode & 1 == 1 {
        cfg.password = Some(Zeroizing::new("secret".to_string()));
    }
    cfg.view_only = mode & 2 != 0;
    cfg.vnc_quality = match (mode >> 2) & 3 {
        0 => VncQuality::Lossless,
        1 => VncQuality::High,
        2 => VncQuality::Medium,
        _ => VncQuality::Low,
    };
    let fb = Arc::new(Mutex::new(Framebuffer::new(64, 48).unwrap()));
    let (_cmd_tx, cmd_rx) = mpsc::channel(16);
    let (ev_tx, mut ev_rx) = mpsc::channel(16);
    rt.block_on(async {
        let run = run_on_stream(
            cfg,
            BufReader::new(Cursor::new(rest.to_vec())),
            tokio::io::sink(),
            fb,
            cmd_rx,
            ev_tx,
        );
        let drain = async { while ev_rx.recv().await.is_some() {} };
        let _ = tokio::join!(run, drain);
    });
});
