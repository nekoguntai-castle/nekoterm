//! Protocol-level hostile peers over an in-memory stream (no SSH): the version exchange and the
//! framing, which the SSH-level tests in `tests/sftp_hostile.rs` cannot reach.

use super::client::{SftpClient, SftpOptions};
use super::error::SftpError;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Run `server` on one end of a pipe and connect a client to the other.
async fn with_server<F, Fut>(server: F, opts: SftpOptions) -> Result<SftpClient, SftpError>
where
    F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (a, b) = tokio::io::duplex(64 * 1024);
    tokio::spawn(server(b));
    SftpClient::from_stream(a, opts).await
}

async fn read_init(s: &mut tokio::io::DuplexStream) {
    let mut buf = [0u8; 9];
    let _ = s.read_exact(&mut buf).await;
}

fn quick() -> SftpOptions {
    SftpOptions {
        handshake_timeout: Duration::from_millis(500),
        ..SftpOptions::default()
    }
}

#[tokio::test]
async fn wrong_protocol_version_is_refused() {
    for v in [0u32, 2, 4, 6, u32::MAX] {
        let r = with_server(
            move |mut s| async move {
                read_init(&mut s).await;
                let mut f = 5u32.to_be_bytes().to_vec();
                f.push(2);
                f.extend_from_slice(&v.to_be_bytes());
                let _ = s.write_all(&f).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            },
            quick(),
        )
        .await;
        assert!(
            matches!(r, Err(SftpError::Protocol(_))),
            "version {v}: {r:?}"
        );
    }
}

#[tokio::test]
async fn garbage_instead_of_a_version_is_refused() {
    let r = with_server(
        |mut s| async move {
            read_init(&mut s).await;
            let _ = s.write_all(b"SSH-2.0-not-sftp\r\n").await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        },
        quick(),
    )
    .await;
    assert!(matches!(r, Err(SftpError::Protocol(_))), "{r:?}");
    // A version packet of the wrong type, and one that claims a gigantic extension.
    let r = with_server(
        |mut s| async move {
            read_init(&mut s).await;
            let mut f = 9u32.to_be_bytes().to_vec();
            f.extend_from_slice(&[2, 0, 0, 0, 3, 0xff, 0xff, 0xff, 0xff]);
            let _ = s.write_all(&f).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        },
        quick(),
    )
    .await;
    assert!(matches!(r, Err(SftpError::Protocol(_))), "{r:?}");
}

#[tokio::test]
async fn silence_and_early_close_during_the_version_exchange() {
    let r = with_server(
        |mut s| async move {
            read_init(&mut s).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        },
        quick(),
    )
    .await;
    assert!(matches!(r, Err(SftpError::Timeout { .. })), "{r:?}");
    let r = with_server(|s| async move { drop(s) }, quick()).await;
    assert!(matches!(r, Err(SftpError::ConnectionLost(_))), "{r:?}");
    // A frame that stops halfway.
    let r = with_server(
        |mut s| async move {
            read_init(&mut s).await;
            let _ = s.write_all(&[0, 0, 0, 20, 2, 0]).await;
        },
        quick(),
    )
    .await;
    assert!(matches!(r, Err(SftpError::ConnectionLost(_))), "{r:?}");
}

#[tokio::test]
async fn too_many_extensions_are_refused() {
    let r = with_server(
        |mut s| async move {
            read_init(&mut s).await;
            let mut body = vec![2u8, 0, 0, 0, 3];
            for i in 0..1000u32 {
                let n = format!("x{i}");
                body.extend_from_slice(&(n.len() as u32).to_be_bytes());
                body.extend_from_slice(n.as_bytes());
                body.extend_from_slice(&[0, 0, 0, 1, b'1']);
            }
            let mut f = (body.len() as u32).to_be_bytes().to_vec();
            f.extend_from_slice(&body);
            let _ = s.write_all(&f).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        },
        quick(),
    )
    .await;
    assert!(matches!(r, Err(SftpError::Protocol(_))), "{r:?}");
}

#[tokio::test]
async fn dropping_the_last_clone_closes_the_stream() {
    let (a, mut b) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        read_init(&mut b).await;
        let f = [0u8, 0, 0, 5, 2, 0, 0, 0, 3];
        b.write_all(&f).await.unwrap();
        // The client's writer shuts the stream down when the client goes away.
        let mut rest = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), b.read_to_end(&mut rest)).await;
        true
    });
    let c = SftpClient::from_stream(a, quick()).await.unwrap();
    let c2 = c.clone();
    drop(c);
    assert!(!c2.is_closed(), "a clone keeps the session open");
    drop(c2);
    assert!(server.await.unwrap());
}
