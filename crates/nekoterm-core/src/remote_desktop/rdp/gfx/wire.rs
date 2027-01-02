//! Wire encoding and decoding for `MS-RDPEGFX` graphics pipeline PDUs.

use super::GfxError;

/// Dynamic Virtual Channel name for `MS-RDPEGFX`.
pub const GFX_DVC_NAME: &str = "Microsoft::Windows::RDS::Graphics";
/// Maximum reassembled DVC message size for the graphics pipeline (16 MiB).
pub const MAX_GFX_DVC_MESSAGE: usize = 16 * 1024 * 1024;

// MS-RDPEGFX §2.2.1.5 command IDs
pub const CMDID_WIRETOSURFACE_1: u16 = 0x0001;
pub const CMDID_WIRETOSURFACE_2: u16 = 0x0002;
pub const CMDID_DELETEENCODINGCONTEXT: u16 = 0x0003;
pub const CMDID_SOLIDFILL: u16 = 0x0004;
pub const CMDID_SURFACETOSURFACE: u16 = 0x0005;
pub const CMDID_SURFACETOCACHE: u16 = 0x0006;
pub const CMDID_CACHETOSURFACE: u16 = 0x0007;
pub const CMDID_EVICTCACHEENTRY: u16 = 0x0008;
pub const CMDID_CREATESURFACE: u16 = 0x0009;
pub const CMDID_DELETESURFACE: u16 = 0x000A;
pub const CMDID_STARTFRAME: u16 = 0x000B;
pub const CMDID_ENDFRAME: u16 = 0x000C;
pub const CMDID_FRAMEACKNOWLEDGE: u16 = 0x000D;
pub const CMDID_RESETGRAPHICS: u16 = 0x000E;
pub const CMDID_MAPSURFACETOOUTPUT: u16 = 0x000F;
pub const CMDID_CACHEIMPORTOFFER: u16 = 0x0010;
pub const CMDID_CACHEIMPORTREPLY: u16 = 0x0011;
pub const CMDID_CAPSADVERTISE: u16 = 0x0012;
pub const CMDID_CAPSCONFIRM: u16 = 0x0013;
pub const CMDID_MAPSURFACETOWINDOW: u16 = 0x0015;
pub const CMDID_QOEFRAMEACKNOWLEDGE: u16 = 0x0016;
pub const CMDID_MAPSURFACETOSCALEDOUTPUT: u16 = 0x0017;
pub const CMDID_MAPSURFACETOSCALEDWINDOW: u16 = 0x0018;

// MS-RDPEGFX §2.2.1.4 pixel formats
pub const PIXEL_FORMAT_XRGB_8888: u8 = 0x20;
pub const PIXEL_FORMAT_ARGB_8888: u8 = 0x21;

// MS-RDPEGFX §2.2.2.1 / §2.2.2.2 codec IDs
pub const CODEC_UNCOMPRESSED: u16 = 0x0000;
pub const CODEC_CAVIDEO: u16 = 0x0003;
pub const CODEC_CLEARCODEC: u16 = 0x0008;
pub const CODEC_CAPROGRESSIVE: u16 = 0x0009;
pub const CODEC_PLANAR: u16 = 0x000A;
pub const CODEC_AVC420: u16 = 0x000B;
pub const CODEC_ALPHA: u16 = 0x000C;
pub const CODEC_AVC444: u16 = 0x000E;
pub const CODEC_AVC444V2: u16 = 0x000F;

// MS-RDPEGFX §2.2.3 capability versions & flags
pub const CAPVERSION_8: u32 = 0x0008_0004;
pub const CAPVERSION_81: u32 = 0x0008_0105;
pub const CAPVERSION_10: u32 = 0x000A_0002;
pub const CAPVERSION_104: u32 = 0x000A_0400;

pub const CAPS_FLAG_SMALL_CACHE: u32 = 0x0000_0002;
pub const CAPS_FLAG_AVC420_ENABLED: u32 = 0x0000_0010;
pub const CAPS_FLAG_AVC_DISABLED: u32 = 0x0000_0020;

/// Maximum number of rectangles or points allowed in a single SolidFill / SurfaceToSurface /
/// CacheToSurface PDU.
const MAX_PDU_ITEMS: usize = 4096;
/// Maximum number of PDUs decoded from a single segmented GFX message.
const MAX_PDUS_PER_MESSAGE: usize = 4096;

/// Wire `RDPGFX_RECT16` (exclusive right/bottom coordinates, MS-RDPEGFX §2.2.1.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawRect {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

/// Decoded server-to-client `MS-RDPEGFX` PDU.
#[derive(Debug, PartialEq, Eq)]
pub enum ServerPdu<'a> {
    CapsConfirm {
        version: u32,
        flags: u32,
    },
    ResetGraphics {
        width: u32,
        height: u32,
        monitor_count: u32,
    },
    CreateSurface {
        surface_id: u16,
        width: u16,
        height: u16,
        pixel_format: u8,
    },
    DeleteSurface {
        surface_id: u16,
    },
    MapSurfaceToOutput {
        surface_id: u16,
        origin_x: u32,
        origin_y: u32,
    },
    StartFrame {
        timestamp: u32,
        frame_id: u32,
    },
    EndFrame {
        frame_id: u32,
    },
    WireToSurface1 {
        surface_id: u16,
        codec_id: u16,
        pixel_format: u8,
        dest_rect: RawRect,
        bitmap_data: &'a [u8],
    },
    WireToSurface2 {
        surface_id: u16,
        codec_id: u16,
        codec_context_id: u32,
        pixel_format: u8,
        bitmap_data: &'a [u8],
    },
    DeleteEncodingContext {
        surface_id: u16,
        codec_context_id: u32,
    },
    SolidFill {
        surface_id: u16,
        color: [u8; 4],
        rects: Vec<RawRect>,
    },
    SurfaceToSurface {
        src_surface_id: u16,
        dst_surface_id: u16,
        src_rect: RawRect,
        dest_pts: Vec<(i16, i16)>,
    },
    SurfaceToCache {
        surface_id: u16,
        cache_key: u64,
        cache_slot: u16,
        src_rect: RawRect,
    },
    CacheToSurface {
        cache_slot: u16,
        surface_id: u16,
        dest_pts: Vec<(i16, i16)>,
    },
    EvictCacheEntry {
        cache_slot: u16,
    },
    CacheImportOffer,
    CacheImportReply,
    QoeFrameAcknowledge,
}

fn push_header(out: &mut Vec<u8>, cmd_id: u16, pdu_len: u32) {
    out.extend_from_slice(&cmd_id.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // flags = 0
    out.extend_from_slice(&pdu_len.to_le_bytes());
}

/// Encode `RDPGFX_CAPS_ADVERTISE_PDU` offering v8, v8.1, v10, and v10.4 with `SMALL_CACHE` and
/// AVC explicitly disabled (no AVC420 flag on v8.1, `AVC_DISABLED` set on v10 / v10.4).
pub fn encode_caps_advertise() -> Vec<u8> {
    let capsets: [(u32, u32); 4] = [
        (CAPVERSION_8, CAPS_FLAG_SMALL_CACHE),
        (CAPVERSION_81, CAPS_FLAG_SMALL_CACHE),
        (
            CAPVERSION_10,
            CAPS_FLAG_SMALL_CACHE | CAPS_FLAG_AVC_DISABLED,
        ),
        (
            CAPVERSION_104,
            CAPS_FLAG_SMALL_CACHE | CAPS_FLAG_AVC_DISABLED,
        ),
    ];
    let pdu_len = 8 + 2 + (capsets.len() as u32) * 12;
    let mut out = Vec::with_capacity(pdu_len as usize);
    push_header(&mut out, CMDID_CAPSADVERTISE, pdu_len);
    out.extend_from_slice(&(capsets.len() as u16).to_le_bytes());
    for (version, flags) in capsets {
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes()); // capsDataLength = 4
        out.extend_from_slice(&flags.to_le_bytes());
    }
    out
}

/// Encode `RDPGFX_FRAME_ACKNOWLEDGE_PDU`.
///
/// `queue_depth` is clamped to `0xFFFF_FFFE` so it can never accidentally encode
/// `SUSPEND_FRAME_ACKNOWLEDGEMENT` (`0xFFFF_FFFF`).
pub fn encode_frame_acknowledge(
    queue_depth: u32,
    frame_id: u32,
    total_frames_decoded: u32,
) -> Vec<u8> {
    let safe_depth = queue_depth.min(0xFFFF_FFFE);
    let mut out = Vec::with_capacity(20);
    push_header(&mut out, CMDID_FRAMEACKNOWLEDGE, 20);
    out.extend_from_slice(&safe_depth.to_le_bytes());
    out.extend_from_slice(&frame_id.to_le_bytes());
    out.extend_from_slice(&total_frames_decoded.to_le_bytes());
    out
}

/// Encode an empty `RDPGFX_CACHE_IMPORT_REPLY_PDU` (`importedEntriesCount = 0`).
pub fn encode_cache_import_reply_empty() -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    push_header(&mut out, CMDID_CACHEIMPORTREPLY, 10);
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, GfxError> {
    if *pos >= buf.len() {
        return Err(GfxError::Protocol("truncated RDPGFX u8".into()));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Result<u16, GfxError> {
    let end = pos
        .checked_add(2)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| GfxError::Protocol("truncated RDPGFX u16".into()))?;
    let v = u16::from_le_bytes([buf[*pos], buf[*pos + 1]]);
    *pos = end;
    Ok(v)
}

fn read_i16(buf: &[u8], pos: &mut usize) -> Result<i16, GfxError> {
    Ok(read_u16(buf, pos)? as i16)
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, GfxError> {
    let end = pos
        .checked_add(4)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| GfxError::Protocol("truncated RDPGFX u32".into()))?;
    let v = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos = end;
    Ok(v)
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, GfxError> {
    let end = pos
        .checked_add(8)
        .filter(|&e| e <= buf.len())
        .ok_or_else(|| GfxError::Protocol("truncated RDPGFX u64".into()))?;
    let v = u64::from_le_bytes([
        buf[*pos],
        buf[*pos + 1],
        buf[*pos + 2],
        buf[*pos + 3],
        buf[*pos + 4],
        buf[*pos + 5],
        buf[*pos + 6],
        buf[*pos + 7],
    ]);
    *pos = end;
    Ok(v)
}

fn read_rect(buf: &[u8], pos: &mut usize) -> Result<RawRect, GfxError> {
    Ok(RawRect {
        left: read_u16(buf, pos)?,
        top: read_u16(buf, pos)?,
        right: read_u16(buf, pos)?,
        bottom: read_u16(buf, pos)?,
    })
}

fn read_points(buf: &[u8], pos: &mut usize, count: usize) -> Result<Vec<(i16, i16)>, GfxError> {
    if count > MAX_PDU_ITEMS {
        return Err(GfxError::Limit("RDPGFX point count exceeds limit"));
    }
    let need = count
        .checked_mul(4)
        .ok_or(GfxError::Limit("RDPGFX point byte count overflow"))?;
    if buf.len().saturating_sub(*pos) < need {
        return Err(GfxError::Protocol("truncated RDPGFX point array".into()));
    }
    let mut pts = Vec::with_capacity(count);
    for _ in 0..count {
        let x = read_i16(buf, pos)?;
        let y = read_i16(buf, pos)?;
        pts.push((x, y));
    }
    Ok(pts)
}

/// Decode one or more concatenated `MS-RDPEGFX` PDUs from a decompressed ZGFX payload.
pub fn decode_pdu_stream(buf: &[u8]) -> Result<Vec<ServerPdu<'_>>, GfxError> {
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < buf.len() {
        if out.len() >= MAX_PDUS_PER_MESSAGE {
            return Err(GfxError::Limit("too many RDPGFX PDUs in one message"));
        }
        if buf.len() - pos < 8 {
            return Err(GfxError::Protocol("truncated RDPGFX_HEADER".into()));
        }
        let cmd_id = u16::from_le_bytes([buf[pos], buf[pos + 1]]);
        let _flags = u16::from_le_bytes([buf[pos + 2], buf[pos + 3]]);
        let pdu_len =
            u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize;
        if pdu_len < 8 {
            return Err(GfxError::Protocol(format!(
                "invalid RDPGFX pduLength {pdu_len} (< 8)"
            )));
        }
        let end = pos
            .checked_add(pdu_len)
            .filter(|&e| e <= buf.len())
            .ok_or_else(|| GfxError::Protocol("truncated RDPGFX PDU body".into()))?;
        let body = &buf[pos + 8..end];
        pos = end;

        let pdu = decode_single_pdu(cmd_id, body)?;
        out.push(pdu);
    }

    Ok(out)
}

fn decode_single_pdu<'a>(cmd_id: u16, body: &'a [u8]) -> Result<ServerPdu<'a>, GfxError> {
    let mut p = 0usize;
    match cmd_id {
        CMDID_CAPSCONFIRM => {
            let version = read_u32(body, &mut p)?;
            let data_len = read_u32(body, &mut p)? as usize;
            if p.checked_add(data_len).is_none_or(|e| e > body.len()) {
                return Err(GfxError::Protocol("truncated RDPGFX_CAPS_CONFIRM".into()));
            }
            let flags = if data_len >= 4 {
                read_u32(body, &mut p)?
            } else {
                0
            };
            Ok(ServerPdu::CapsConfirm { version, flags })
        }
        CMDID_RESETGRAPHICS => {
            let width = read_u32(body, &mut p)?;
            let height = read_u32(body, &mut p)?;
            let monitor_count = read_u32(body, &mut p)?;
            if monitor_count > 16 {
                return Err(GfxError::Limit("ResetGraphics monitorCount exceeds 16"));
            }
            let mon_bytes = (monitor_count as usize)
                .checked_mul(20)
                .ok_or(GfxError::Limit("ResetGraphics monitorDefArray overflow"))?;
            if p.checked_add(mon_bytes).is_none_or(|e| e > body.len()) {
                return Err(GfxError::Protocol(
                    "truncated ResetGraphics monitors".into(),
                ));
            }
            Ok(ServerPdu::ResetGraphics {
                width,
                height,
                monitor_count,
            })
        }
        CMDID_CREATESURFACE => {
            let surface_id = read_u16(body, &mut p)?;
            let width = read_u16(body, &mut p)?;
            let height = read_u16(body, &mut p)?;
            let pixel_format = read_u8(body, &mut p)?;
            Ok(ServerPdu::CreateSurface {
                surface_id,
                width,
                height,
                pixel_format,
            })
        }
        CMDID_DELETESURFACE => {
            let surface_id = read_u16(body, &mut p)?;
            Ok(ServerPdu::DeleteSurface { surface_id })
        }
        CMDID_MAPSURFACETOOUTPUT => {
            let surface_id = read_u16(body, &mut p)?;
            let _reserved = read_u16(body, &mut p)?;
            let origin_x = read_u32(body, &mut p)?;
            let origin_y = read_u32(body, &mut p)?;
            Ok(ServerPdu::MapSurfaceToOutput {
                surface_id,
                origin_x,
                origin_y,
            })
        }
        CMDID_STARTFRAME => {
            let timestamp = read_u32(body, &mut p)?;
            let frame_id = read_u32(body, &mut p)?;
            Ok(ServerPdu::StartFrame {
                timestamp,
                frame_id,
            })
        }
        CMDID_ENDFRAME => {
            let frame_id = read_u32(body, &mut p)?;
            Ok(ServerPdu::EndFrame { frame_id })
        }
        CMDID_WIRETOSURFACE_1 => {
            let surface_id = read_u16(body, &mut p)?;
            let codec_id = read_u16(body, &mut p)?;
            let pixel_format = read_u8(body, &mut p)?;
            let dest_rect = read_rect(body, &mut p)?;
            let bitmap_len = read_u32(body, &mut p)? as usize;
            let end = p
                .checked_add(bitmap_len)
                .filter(|&e| e <= body.len())
                .ok_or_else(|| GfxError::Protocol("truncated WireToSurface1 bitmapData".into()))?;
            Ok(ServerPdu::WireToSurface1 {
                surface_id,
                codec_id,
                pixel_format,
                dest_rect,
                bitmap_data: &body[p..end],
            })
        }
        CMDID_WIRETOSURFACE_2 => {
            let surface_id = read_u16(body, &mut p)?;
            let codec_id = read_u16(body, &mut p)?;
            let codec_context_id = read_u32(body, &mut p)?;
            let pixel_format = read_u8(body, &mut p)?;
            let bitmap_len = read_u32(body, &mut p)? as usize;
            let end = p
                .checked_add(bitmap_len)
                .filter(|&e| e <= body.len())
                .ok_or_else(|| GfxError::Protocol("truncated WireToSurface2 bitmapData".into()))?;
            Ok(ServerPdu::WireToSurface2 {
                surface_id,
                codec_id,
                codec_context_id,
                pixel_format,
                bitmap_data: &body[p..end],
            })
        }
        CMDID_DELETEENCODINGCONTEXT => {
            let surface_id = read_u16(body, &mut p)?;
            let codec_context_id = read_u32(body, &mut p)?;
            Ok(ServerPdu::DeleteEncodingContext {
                surface_id,
                codec_context_id,
            })
        }
        CMDID_SOLIDFILL => {
            let surface_id = read_u16(body, &mut p)?;
            let b = read_u8(body, &mut p)?;
            let g = read_u8(body, &mut p)?;
            let r = read_u8(body, &mut p)?;
            let a = read_u8(body, &mut p)?;
            let count = usize::from(read_u16(body, &mut p)?);
            if count > MAX_PDU_ITEMS {
                return Err(GfxError::Limit("SolidFill rect count exceeds limit"));
            }
            let need = count
                .checked_mul(8)
                .ok_or(GfxError::Limit("SolidFill byte count overflow"))?;
            if body.len().saturating_sub(p) < need {
                return Err(GfxError::Protocol("truncated SolidFill rect array".into()));
            }
            let mut rects = Vec::with_capacity(count);
            for _ in 0..count {
                rects.push(read_rect(body, &mut p)?);
            }
            Ok(ServerPdu::SolidFill {
                surface_id,
                color: [b, g, r, a],
                rects,
            })
        }
        CMDID_SURFACETOSURFACE => {
            let src_surface_id = read_u16(body, &mut p)?;
            let dst_surface_id = read_u16(body, &mut p)?;
            let src_rect = read_rect(body, &mut p)?;
            let count = usize::from(read_u16(body, &mut p)?);
            let dest_pts = read_points(body, &mut p, count)?;
            Ok(ServerPdu::SurfaceToSurface {
                src_surface_id,
                dst_surface_id,
                src_rect,
                dest_pts,
            })
        }
        CMDID_SURFACETOCACHE => {
            let surface_id = read_u16(body, &mut p)?;
            let cache_key = read_u64(body, &mut p)?;
            let cache_slot = read_u16(body, &mut p)?;
            let src_rect = read_rect(body, &mut p)?;
            Ok(ServerPdu::SurfaceToCache {
                surface_id,
                cache_key,
                cache_slot,
                src_rect,
            })
        }
        CMDID_CACHETOSURFACE => {
            let cache_slot = read_u16(body, &mut p)?;
            let surface_id = read_u16(body, &mut p)?;
            let count = usize::from(read_u16(body, &mut p)?);
            let dest_pts = read_points(body, &mut p, count)?;
            Ok(ServerPdu::CacheToSurface {
                cache_slot,
                surface_id,
                dest_pts,
            })
        }
        CMDID_EVICTCACHEENTRY => {
            let cache_slot = read_u16(body, &mut p)?;
            Ok(ServerPdu::EvictCacheEntry { cache_slot })
        }
        CMDID_CACHEIMPORTOFFER => Ok(ServerPdu::CacheImportOffer),
        CMDID_CACHEIMPORTREPLY => Ok(ServerPdu::CacheImportReply),
        CMDID_QOEFRAMEACKNOWLEDGE => Ok(ServerPdu::QoeFrameAcknowledge),
        CMDID_MAPSURFACETOWINDOW
        | CMDID_MAPSURFACETOSCALEDOUTPUT
        | CMDID_MAPSURFACETOSCALEDWINDOW => Err(GfxError::Protocol(format!(
            "unsupported scaled or window mapping PDU 0x{cmd_id:04x}"
        ))),
        other => Err(GfxError::Protocol(format!(
            "unsupported RDPGFX command ID 0x{other:04x}"
        ))),
    }
}
