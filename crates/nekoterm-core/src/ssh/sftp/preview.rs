//! Bounded, read-only in-memory SFTP file preview reader.
//!
//! Reads remote files strictly in memory with zero temporary files on disk,
//! refusing non-regular files (directories, FIFOs, device nodes, sockets)
//! before `FXP_OPEN` and re-verifying with `FXP_FSTAT` to guard against
//! TOCTOU swaps.

use super::client::{SftpClient, SftpFile};
use super::error::SftpError;
use super::path::RemotePath;
use super::wire::FileType;
use std::time::Duration;

/// Initial probe read size used to sniff safe raster image headers.
pub const PREVIEW_PROBE_BYTES: usize = 32 * 1024;
/// Maximum bytes read for non-image (text, JSON, or binary) previews.
pub const MAX_TEXT_PREVIEW_BYTES: usize = 256 * 1024;
/// Maximum bytes read for safe raster image previews.
pub const MAX_IMAGE_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
/// Overall wall-clock timeout for a single preview fetch.
pub const PREVIEW_TIMEOUT: Duration = Duration::from_secs(10);

/// Options bounding a single [`read_preview`] operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewReadOptions {
    pub probe_bytes: usize,
    pub max_text_bytes: usize,
    pub max_image_bytes: usize,
    pub timeout: Duration,
}

impl Default for PreviewReadOptions {
    fn default() -> Self {
        Self {
            probe_bytes: PREVIEW_PROBE_BYTES,
            max_text_bytes: MAX_TEXT_PREVIEW_BYTES,
            max_image_bytes: MAX_IMAGE_PREVIEW_BYTES,
            timeout: PREVIEW_TIMEOUT,
        }
    }
}

/// Safe raster image formats allowed for inline preview (never SVG, TIFF, or ICO).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterImageFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
}

impl RasterImageFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::WebP => "WebP",
            Self::Bmp => "BMP",
        }
    }
}

/// Result of fetching a bounded remote file preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewFetch {
    /// Non-image bytes (text, JSON, or binary) read up to `max_text_bytes`.
    Bytes {
        bytes: Vec<u8>,
        truncated: bool,
        total_size: Option<u64>,
        /// Size the server's `fstat` reported (not enlarged by what was read), for change checks.
        stat_size: Option<u64>,
        mtime: Option<u32>,
        is_symlink: bool,
    },
    /// Complete safe raster image within `max_image_bytes`.
    Image {
        format: RasterImageFormat,
        bytes: Vec<u8>,
        total_size: u64,
        stat_size: Option<u64>,
        mtime: Option<u32>,
        is_symlink: bool,
    },
    /// Safe raster image whose size exceeds `max_image_bytes`.
    ImageTooLarge {
        format: RasterImageFormat,
        total_size: Option<u64>,
        limit: u64,
        is_symlink: bool,
    },
    /// Target is not a regular file (directory, FIFO, device, socket, or symlink to one).
    NotRegular {
        file_type: FileType,
        is_symlink: bool,
    },
}

/// Sniff safe raster image magic bytes (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`).
///
/// Explicitly excludes SVG, TIFF, ICO, and plain text that happens to start with `"BM"`.
pub fn sniff_raster_image(bytes: &[u8]) -> Option<RasterImageFormat> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(RasterImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(RasterImageFormat::Jpeg);
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(RasterImageFormat::Gif);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(RasterImageFormat::WebP);
    }
    // Validate the BMP file header + DIB header size so ASCII text starting with "BM"
    // is never misclassified as a bitmap.
    if bytes.len() >= 26 && &bytes[..2] == b"BM" && bytes[6..10] == [0, 0, 0, 0] {
        let data_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib_size, 12 | 40 | 52 | 56 | 64 | 108 | 124)
            && data_offset >= 14u32.saturating_add(dib_size)
        {
            return Some(RasterImageFormat::Bmp);
        }
    }
    None
}

/// Fetch a bounded in-memory preview of `path` over SFTP.
///
/// Refuses non-regular targets (directories, FIFOs, devices, sockets, and symlinks to them)
/// before `FXP_OPEN`, re-checks with `FXP_FSTAT` after opening, reads strictly within the
/// configured byte and time budgets, and always closes the remote handle before returning.
pub async fn read_preview(
    client: &SftpClient,
    path: &RemotePath,
    opts: PreviewReadOptions,
) -> Result<PreviewFetch, SftpError> {
    tokio::time::timeout(opts.timeout, read_preview_inner(client, path, opts))
        .await
        .map_err(|_| SftpError::Timeout { op: "preview" })?
}

async fn read_preview_inner(
    client: &SftpClient,
    path: &RemotePath,
    opts: PreviewReadOptions,
) -> Result<PreviewFetch, SftpError> {
    // 1. Pre-open type verification via `lstat` (+ `stat` for symlinks or unknown types)
    //    so opening a FIFO or device node never blocks `sftp-server`.
    let lstat = client.lstat(path).await?;
    let is_symlink = match lstat.file_type() {
        FileType::File => false,
        FileType::Symlink => {
            let target = client.stat(path).await?;
            if target.file_type() != FileType::File {
                return Ok(PreviewFetch::NotRegular {
                    file_type: target.file_type(),
                    is_symlink: true,
                });
            }
            true
        }
        FileType::Dir | FileType::Other => {
            return Ok(PreviewFetch::NotRegular {
                file_type: lstat.file_type(),
                is_symlink: false,
            });
        }
        FileType::Unknown => {
            let target = client.stat(path).await?;
            if target.file_type() != FileType::File {
                return Ok(PreviewFetch::NotRegular {
                    file_type: target.file_type(),
                    is_symlink: false,
                });
            }
            false
        }
    };

    // 2. Open read-only and always close the handle before returning.
    let file = client.open_read(path).await?;
    let result = read_open_file(&file, opts, is_symlink).await;
    let _ = file.close().await;
    result
}

async fn read_open_file(
    file: &SftpFile,
    opts: PreviewReadOptions,
    is_symlink: bool,
) -> Result<PreviewFetch, SftpError> {
    // TOCTOU re-check on the open handle.
    let fstat = file.fstat().await?;
    if fstat.file_type() != FileType::File {
        return Ok(PreviewFetch::NotRegular {
            file_type: fstat.file_type(),
            is_symlink,
        });
    }

    let read_len = usize::try_from(file.limits().read_len.max(1)).unwrap_or(32 * 1024);
    let max_any = opts.max_text_bytes.max(opts.max_image_bytes);
    let probe_target = opts.probe_bytes.min(max_any.saturating_add(1));

    // 3. Initial probe read from offset 0 (never treat `fstat.size == Some(0)` as EOF so
    //    `/proc` and `/sys` virtual files still yield their content).
    let mut buf = Vec::new();
    let mut offset: u64 = 0;
    let mut eof = false;

    while buf.len() < probe_target {
        let want = (probe_target - buf.len()).min(read_len);
        let want_u32 = u32::try_from(want).unwrap_or(u32::MAX).max(1);
        let chunk = file.read_at(offset, want_u32).await?;
        if chunk.is_empty() {
            eof = true;
            break;
        }
        offset = offset.saturating_add(chunk.len() as u64);
        buf.extend_from_slice(&chunk);
    }

    if let Some(format) = sniff_raster_image(&buf) {
        let limit = opts.max_image_bytes as u64;
        if let Some(sz) = fstat.size
            && sz > limit
        {
            return Ok(PreviewFetch::ImageTooLarge {
                format,
                total_size: Some(sz),
                limit,
                is_symlink,
            });
        }
        if buf.len() > opts.max_image_bytes {
            return Ok(PreviewFetch::ImageTooLarge {
                format,
                total_size: None,
                limit,
                is_symlink,
            });
        }
        let image_stop = opts.max_image_bytes.saturating_add(1);
        if !eof {
            while buf.len() < image_stop {
                let want = (image_stop - buf.len()).min(read_len);
                let want_u32 = u32::try_from(want).unwrap_or(u32::MAX).max(1);
                let chunk = file.read_at(offset, want_u32).await?;
                if chunk.is_empty() {
                    break;
                }
                offset = offset.saturating_add(chunk.len() as u64);
                buf.extend_from_slice(&chunk);
            }
        }
        if buf.len() > opts.max_image_bytes {
            return Ok(PreviewFetch::ImageTooLarge {
                format,
                total_size: None,
                limit,
                is_symlink,
            });
        }
        let total_size = buf.len() as u64;
        return Ok(PreviewFetch::Image {
            format,
            bytes: buf,
            total_size,
            stat_size: fstat.size,
            mtime: fstat.mtime,
            is_symlink,
        });
    }

    // Non-image (text, JSON, or binary): read until EOF or `max_text_bytes + 1`.
    let text_stop = opts.max_text_bytes.saturating_add(1);
    if !eof {
        while buf.len() < text_stop {
            let want = (text_stop - buf.len()).min(read_len);
            let want_u32 = u32::try_from(want).unwrap_or(u32::MAX).max(1);
            let chunk = file.read_at(offset, want_u32).await?;
            if chunk.is_empty() {
                break;
            }
            offset = offset.saturating_add(chunk.len() as u64);
            buf.extend_from_slice(&chunk);
        }
    }

    let truncated = buf.len() > opts.max_text_bytes;
    if truncated {
        buf.truncate(opts.max_text_bytes);
    }
    let total_size = fstat.size.map(|s| s.max(buf.len() as u64));

    Ok(PreviewFetch::Bytes {
        bytes: buf,
        truncated,
        total_size,
        stat_size: fstat.size,
        mtime: fstat.mtime,
        is_symlink,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::sftp::client::SftpOptions;
    use crate::ssh::sftp::wire::{
        Attrs, FXP_ATTRS, FXP_CLOSE, FXP_DATA, FXP_FSTAT, FXP_HANDLE, FXP_LSTAT, FXP_OPEN,
        FXP_READ, FXP_STAT, FXP_STATUS, FXP_VERSION, Rd, StatusCode, Wr,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone)]
    struct MockFile {
        lstat: Attrs,
        stat: Attrs,
        fstat: Attrs,
        data: Vec<u8>,
        read_delay: Option<Duration>,
    }

    #[derive(Default)]
    struct ServerCounters {
        opens: AtomicUsize,
        reads: AtomicUsize,
        closes: AtomicUsize,
    }

    fn regular_attrs(size: Option<u64>) -> Attrs {
        Attrs {
            size,
            permissions: Some(0o100_644),
            atime: Some(1_700_000_000),
            mtime: Some(1_700_000_000),
            ..Attrs::default()
        }
    }

    async fn read_frame(s: &mut tokio::io::DuplexStream) -> Option<Vec<u8>> {
        let mut lenb = [0u8; 4];
        s.read_exact(&mut lenb).await.ok()?;
        let len = u32::from_be_bytes(lenb) as usize;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).await.ok()?;
        Some(body)
    }

    async fn spawn_mock_sftp(file: MockFile) -> (SftpClient, Arc<ServerCounters>) {
        let counters = Arc::new(ServerCounters::default());
        let counters_srv = Arc::clone(&counters);
        let (a, mut b) = tokio::io::duplex(256 * 1024);

        tokio::spawn(async move {
            // Version handshake
            let Some(_init) = read_frame(&mut b).await else {
                return;
            };
            let mut ver = Wr::new(FXP_VERSION, 16);
            ver.u32(3);
            let _ = b.write_all(&ver.finish()).await;

            while let Some(frame) = read_frame(&mut b).await {
                let mut rd = Rd::new(&frame);
                let Ok(ty) = rd.u8() else { break };
                let Ok(id) = rd.u32() else { break };

                let reply = match ty {
                    FXP_LSTAT => {
                        let mut w = Wr::new(FXP_ATTRS, 64);
                        w.u32(id).attrs(&file.lstat);
                        w.finish()
                    }
                    FXP_STAT => {
                        let mut w = Wr::new(FXP_ATTRS, 64);
                        w.u32(id).attrs(&file.stat);
                        w.finish()
                    }
                    FXP_OPEN => {
                        counters_srv.opens.fetch_add(1, Ordering::SeqCst);
                        let mut w = Wr::new(FXP_HANDLE, 32);
                        w.u32(id).string(b"h1");
                        w.finish()
                    }
                    FXP_FSTAT => {
                        let mut w = Wr::new(FXP_ATTRS, 64);
                        w.u32(id).attrs(&file.fstat);
                        w.finish()
                    }
                    FXP_READ => {
                        counters_srv.reads.fetch_add(1, Ordering::SeqCst);
                        if let Some(delay) = file.read_delay {
                            tokio::time::sleep(delay).await;
                        }
                        let _handle = rd.string();
                        let offset = rd.u64().unwrap_or(0) as usize;
                        let len = rd.u32().unwrap_or(0) as usize;
                        if offset >= file.data.len() {
                            let mut w = Wr::new(FXP_STATUS, 32);
                            w.u32(id).u32(StatusCode::EOF.0).string(b"eof").string(b"");
                            w.finish()
                        } else {
                            let end = (offset + len).min(file.data.len());
                            let slice = &file.data[offset..end];
                            let mut w = Wr::new(FXP_DATA, slice.len() + 16);
                            w.u32(id).string(slice);
                            w.finish()
                        }
                    }
                    FXP_CLOSE => {
                        counters_srv.closes.fetch_add(1, Ordering::SeqCst);
                        let mut w = Wr::new(FXP_STATUS, 32);
                        w.u32(id).u32(StatusCode::OK.0).string(b"ok").string(b"");
                        w.finish()
                    }
                    _ => {
                        let mut w = Wr::new(FXP_STATUS, 32);
                        w.u32(id)
                            .u32(StatusCode::OP_UNSUPPORTED.0)
                            .string(b"unsupported")
                            .string(b"");
                        w.finish()
                    }
                };
                if b.write_all(&reply).await.is_err() {
                    break;
                }
            }
        });

        let client = SftpClient::from_stream(a, SftpOptions::default())
            .await
            .expect("mock sftp handshake");
        (client, counters)
    }

    #[test]
    fn sniff_raster_image_accepts_safe_formats_and_rejects_others() {
        assert_eq!(
            sniff_raster_image(b"\x89PNG\r\n\x1a\nrest"),
            Some(RasterImageFormat::Png)
        );
        assert_eq!(
            sniff_raster_image(b"\xFF\xD8\xFF\xE0jpeg"),
            Some(RasterImageFormat::Jpeg)
        );
        assert_eq!(
            sniff_raster_image(b"GIF89a\x01\x00"),
            Some(RasterImageFormat::Gif)
        );
        assert_eq!(
            sniff_raster_image(b"RIFF\x24\x00\x00\x00WEBPdata"),
            Some(RasterImageFormat::WebP)
        );
        // Valid minimal BMP header (14-byte file header + 40-byte BITMAPINFOHEADER)
        let mut bmp = vec![0u8; 54];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        assert_eq!(sniff_raster_image(&bmp), Some(RasterImageFormat::Bmp));

        // Plain text starting with "BM" must not be misclassified as BMP.
        assert_eq!(
            sniff_raster_image(b"BM25 ranking algorithm notes with plenty of text"),
            None
        );
        // SVG, TIFF, ICO must NEVER be accepted as raster images.
        assert_eq!(
            sniff_raster_image(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
        assert_eq!(sniff_raster_image(b"II*\x00\x08\x00\x00\x00"), None);
        assert_eq!(sniff_raster_image(b"MM\x00*\x00\x00\x00\x08"), None);
        assert_eq!(sniff_raster_image(b"\x00\x00\x01\x00\x01\x00"), None);
    }

    #[tokio::test]
    async fn regular_text_file_is_read_in_full_and_closed() {
        let data = b"hello world\nline two\n".to_vec();
        let attrs = regular_attrs(Some(data.len() as u64));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: attrs.clone(),
            stat: attrs.clone(),
            fstat: attrs,
            data: data.clone(),
            read_delay: None,
        })
        .await;

        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/a.txt"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("preview");
        assert_eq!(
            fetch,
            PreviewFetch::Bytes {
                bytes: data,
                truncated: false,
                total_size: Some(21),
                stat_size: Some(21),
                mtime: Some(1_700_000_000),
                is_symlink: false,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn text_file_truncates_at_max_text_bytes() {
        let data = vec![b'x'; 500];
        let attrs = regular_attrs(Some(500));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: attrs.clone(),
            stat: attrs.clone(),
            fstat: attrs,
            data,
            read_delay: None,
        })
        .await;

        let opts = PreviewReadOptions {
            probe_bytes: 32,
            max_text_bytes: 128,
            max_image_bytes: 1024,
            timeout: Duration::from_secs(5),
        };
        let fetch = read_preview(&client, &RemotePath::from("/tmp/big.log"), opts)
            .await
            .expect("preview");
        assert_eq!(
            fetch,
            PreviewFetch::Bytes {
                bytes: vec![b'x'; 128],
                truncated: true,
                total_size: Some(500),
                stat_size: Some(500),
                mtime: Some(1_700_000_000),
                is_symlink: false,
            }
        );
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn proc_style_zero_size_file_still_reads_content() {
        let data = b"processor\t: 0\nmodel name\t: virtual\n".to_vec();
        let attrs = regular_attrs(Some(0));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: attrs.clone(),
            stat: attrs.clone(),
            fstat: attrs,
            data: data.clone(),
            read_delay: None,
        })
        .await;

        let fetch = read_preview(
            &client,
            &RemotePath::from("/proc/cpuinfo"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("preview");
        assert_eq!(
            fetch,
            PreviewFetch::Bytes {
                bytes: data.clone(),
                truncated: false,
                total_size: Some(data.len() as u64),
                stat_size: Some(data.len() as u64),
                mtime: Some(1_700_000_000),
                is_symlink: false,
            }
        );
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn raster_image_under_and_over_limit_including_lying_fstat() {
        // Under limit
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[1u8; 64]);
        let attrs = regular_attrs(Some(png.len() as u64));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: attrs.clone(),
            stat: attrs.clone(),
            fstat: attrs,
            data: png.clone(),
            read_delay: None,
        })
        .await;
        let opts = PreviewReadOptions {
            probe_bytes: 32,
            max_text_bytes: 64,
            max_image_bytes: 128,
            timeout: Duration::from_secs(5),
        };
        let fetch = read_preview(&client, &RemotePath::from("/img.png"), opts)
            .await
            .expect("image preview");
        assert_eq!(
            fetch,
            PreviewFetch::Image {
                format: RasterImageFormat::Png,
                bytes: png,
                total_size: 72,
                stat_size: Some(72),
                mtime: Some(1_700_000_000),
                is_symlink: false,
            }
        );
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);

        // Over limit reported by fstat (stops after probe without reading the whole stream)
        let mut big_png = b"\x89PNG\r\n\x1a\n".to_vec();
        big_png.extend_from_slice(&[2u8; 512]);
        let big_attrs = regular_attrs(Some(5000));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: big_attrs.clone(),
            stat: big_attrs.clone(),
            fstat: big_attrs,
            data: big_png.clone(),
            read_delay: None,
        })
        .await;
        let fetch = read_preview(&client, &RemotePath::from("/big.png"), opts)
            .await
            .expect("too large");
        assert_eq!(
            fetch,
            PreviewFetch::ImageTooLarge {
                format: RasterImageFormat::Png,
                total_size: Some(5000),
                limit: 128,
                is_symlink: false,
            }
        );
        assert_eq!(counters.reads.load(Ordering::SeqCst), 1);
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);

        // Lying fstat (claims size = 10, actually streams 520 bytes)
        let lying_attrs = regular_attrs(Some(10));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: lying_attrs.clone(),
            stat: lying_attrs.clone(),
            fstat: lying_attrs,
            data: big_png,
            read_delay: None,
        })
        .await;
        let fetch = read_preview(&client, &RemotePath::from("/lying.png"), opts)
            .await
            .expect("lying too large");
        assert_eq!(
            fetch,
            PreviewFetch::ImageTooLarge {
                format: RasterImageFormat::Png,
                total_size: None,
                limit: 128,
                is_symlink: false,
            }
        );
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn fifo_dir_and_symlink_to_dir_refused_before_open_read() {
        for (mode, expected) in [
            (0o010_644, FileType::Other), // FIFO
            (0o020_666, FileType::Other), // Char device
            (0o060_660, FileType::Other), // Block device
            (0o140_755, FileType::Other), // Socket
            (0o040_755, FileType::Dir),   // Directory
        ] {
            let attrs = Attrs {
                permissions: Some(mode),
                ..Attrs::default()
            };
            let (client, counters) = spawn_mock_sftp(MockFile {
                lstat: attrs.clone(),
                stat: attrs.clone(),
                fstat: attrs,
                data: Vec::new(),
                read_delay: None,
            })
            .await;

            let fetch = read_preview(
                &client,
                &RemotePath::from("/dev/special"),
                PreviewReadOptions::default(),
            )
            .await
            .expect("refused cleanly");
            assert_eq!(
                fetch,
                PreviewFetch::NotRegular {
                    file_type: expected,
                    is_symlink: false,
                }
            );
            assert_eq!(
                counters.opens.load(Ordering::SeqCst),
                0,
                "must never open non-regular mode {mode:o}"
            );
        }

        // Symlink -> directory: refused before open_read with is_symlink = true
        let link_attrs = Attrs {
            permissions: Some(0o120_777),
            ..Attrs::default()
        };
        let dir_attrs = Attrs {
            permissions: Some(0o040_755),
            ..Attrs::default()
        };
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: link_attrs,
            stat: dir_attrs.clone(),
            fstat: dir_attrs,
            data: Vec::new(),
            read_delay: None,
        })
        .await;
        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/link-to-dir"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("symlink to dir");
        assert_eq!(
            fetch,
            PreviewFetch::NotRegular {
                file_type: FileType::Dir,
                is_symlink: true,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 0);

        // Symlink -> regular file: succeeds with is_symlink = true
        let file_attrs = regular_attrs(Some(4));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: Attrs {
                permissions: Some(0o120_777),
                ..Attrs::default()
            },
            stat: file_attrs.clone(),
            fstat: file_attrs,
            data: b"good".to_vec(),
            read_delay: None,
        })
        .await;
        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/link-to-file"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("symlink to file");
        assert_eq!(
            fetch,
            PreviewFetch::Bytes {
                bytes: b"good".to_vec(),
                truncated: false,
                total_size: Some(4),
                stat_size: Some(4),
                mtime: Some(1_700_000_000),
                is_symlink: true,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn toctou_fstat_refuses_non_regular_and_closes_handle() {
        let reg = regular_attrs(Some(10));
        let fifo = Attrs {
            permissions: Some(0o010_644),
            ..Attrs::default()
        };
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: reg.clone(),
            stat: reg,
            fstat: fifo,
            data: b"should-not-read".to_vec(),
            read_delay: None,
        })
        .await;

        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/swapped"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("toctou refused");
        assert_eq!(
            fetch,
            PreviewFetch::NotRegular {
                file_type: FileType::Other,
                is_symlink: false,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counters.reads.load(Ordering::SeqCst), 0);
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_file_type_is_refused_before_open_and_in_fstat() {
        // lstat + stat both omit permissions -> FileType::Unknown refused before FXP_OPEN.
        let unknown = Attrs {
            size: Some(12),
            permissions: None,
            ..Attrs::default()
        };
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: unknown.clone(),
            stat: unknown.clone(),
            fstat: unknown.clone(),
            data: b"should-not-read".to_vec(),
            read_delay: None,
        })
        .await;
        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/unknown"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("unknown refused");
        assert_eq!(
            fetch,
            PreviewFetch::NotRegular {
                file_type: FileType::Unknown,
                is_symlink: false,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 0);

        // lstat says regular file, fstat omits permissions -> closed immediately without reading.
        let reg = regular_attrs(Some(12));
        let (client, counters) = spawn_mock_sftp(MockFile {
            lstat: reg.clone(),
            stat: reg,
            fstat: unknown,
            data: b"should-not-read".to_vec(),
            read_delay: None,
        })
        .await;
        let fetch = read_preview(
            &client,
            &RemotePath::from("/tmp/fstat-unknown"),
            PreviewReadOptions::default(),
        )
        .await
        .expect("fstat unknown refused");
        assert_eq!(
            fetch,
            PreviewFetch::NotRegular {
                file_type: FileType::Unknown,
                is_symlink: false,
            }
        );
        assert_eq!(counters.opens.load(Ordering::SeqCst), 1);
        assert_eq!(counters.reads.load(Ordering::SeqCst), 0);
        assert_eq!(counters.closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preview_respects_timeout() {
        let reg = regular_attrs(Some(10));
        let (client, _counters) = spawn_mock_sftp(MockFile {
            lstat: reg.clone(),
            stat: reg.clone(),
            fstat: reg,
            data: b"slow".to_vec(),
            read_delay: Some(Duration::from_millis(250)),
        })
        .await;

        let opts = PreviewReadOptions {
            timeout: Duration::from_millis(40),
            ..PreviewReadOptions::default()
        };
        let err = read_preview(&client, &RemotePath::from("/tmp/slow"), opts)
            .await
            .expect_err("should time out");
        assert_eq!(err, SftpError::Timeout { op: "preview" });
    }
}
