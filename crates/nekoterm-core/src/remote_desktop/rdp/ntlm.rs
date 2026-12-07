//! Pure-Rust NTLMv2 (`MS-NLMP`) client authentication, Extended Protection for Authentication
//! (EPA channel bindings), MIC computation, and persistent RC4 sealing/signing (`NTLM_Seal` /
//! `NTLM_Unseal`) for RDP CredSSP/NLA.
//!
//! All password digests, session keys, and RC4 cipher states are wrapped in [`Zeroizing`] or
//! zeroized on [`Drop`]. Weak or NTLMv1 downgrades (missing `EXTENDED_SESSIONSECURITY` or
//! `128`-bit encryption) are unconditionally refused.

use crate::remote_desktop::RemoteDesktopError;
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::{Zeroize, Zeroizing};

/// NTLMSSP protocol signature (`"NTLMSSP\0"`).
pub const NTLMSSP_SIGNATURE: &[u8; 8] = b"NTLMSSP\0";

// MS-NLMP §2.2.2.5 Negotiate flags
pub const NTLMSSP_NEGOTIATE_UNICODE: u32 = 0x0000_0001;
pub const NTLMSSP_REQUEST_TARGET: u32 = 0x0000_0004;
pub const NTLMSSP_NEGOTIATE_SIGN: u32 = 0x0000_0010;
pub const NTLMSSP_NEGOTIATE_SEAL: u32 = 0x0000_0020;
pub const NTLMSSP_NEGOTIATE_NTLM: u32 = 0x0000_0200;
pub const NTLMSSP_NEGOTIATE_ALWAYS_SIGN: u32 = 0x0000_8000;
pub const NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY: u32 = 0x0008_0000;
pub const NTLMSSP_NEGOTIATE_TARGET_INFO: u32 = 0x0080_0000;
pub const NTLMSSP_NEGOTIATE_VERSION: u32 = 0x0200_0000;
pub const NTLMSSP_NEGOTIATE_128: u32 = 0x2000_0000;
pub const NTLMSSP_NEGOTIATE_KEY_EXCH: u32 = 0x4000_0000;
pub const NTLMSSP_NEGOTIATE_56: u32 = 0x8000_0000;

/// Flags requested by the client in `NEGOTIATE_MESSAGE`.
pub const CLIENT_NEGOTIATE_FLAGS: u32 = NTLMSSP_NEGOTIATE_UNICODE
    | NTLMSSP_REQUEST_TARGET
    | NTLMSSP_NEGOTIATE_SIGN
    | NTLMSSP_NEGOTIATE_SEAL
    | NTLMSSP_NEGOTIATE_NTLM
    | NTLMSSP_NEGOTIATE_ALWAYS_SIGN
    | NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY
    | NTLMSSP_NEGOTIATE_TARGET_INFO
    | NTLMSSP_NEGOTIATE_VERSION
    | NTLMSSP_NEGOTIATE_128
    | NTLMSSP_NEGOTIATE_KEY_EXCH
    | NTLMSSP_NEGOTIATE_56;

// MS-NLMP §2.2.2.1 AV_PAIR identifiers
const MSV_AV_EOL: u16 = 0x0000;
const MSV_AV_FLAGS: u16 = 0x0006;
const MSV_AV_TIMESTAMP: u16 = 0x0007;
const MSV_AV_CHANNEL_BINDINGS: u16 = 0x000A;

/// `MsvAvFlags` bit indicating that a MIC is present in `AUTHENTICATE_MESSAGE`.
const MSV_AV_FLAGS_MIC_PROVIDED: u32 = 0x0000_0002;

/// MS-NLMP §2.2.2.10 Windows 10 version structure (`10.0.19041`, `NTLMSSP_REVISION_W2K3`).
const CLIENT_VERSION: [u8; 8] = [10, 0, 0x61, 0x4A, 0, 0, 0, 15];

// MS-NLMP §3.4.5.2 / §3.4.5.3 magic constants (including NUL terminator)
const CLIENT_SIGNING_MAGIC: &[u8] = b"session key to client-to-server signing key magic constant\0";
const SERVER_SIGNING_MAGIC: &[u8] = b"session key to server-to-client signing key magic constant\0";
const CLIENT_SEALING_MAGIC: &[u8] = b"session key to client-to-server sealing key magic constant\0";
const SERVER_SEALING_MAGIC: &[u8] = b"session key to server-to-client sealing key magic constant\0";

/// Windows FILETIME epoch offset relative to Unix epoch (seconds from 1601-01-01 to 1970-01-01).
const FILETIME_UNIX_DIFF_SECS: u64 = 11_644_473_600;
const FILETIME_TICKS_PER_SEC: u64 = 10_000_000;

/// Constant-time slice equality check.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

// ---------------------------------------------------------------------------
// RFC 1320 MD4
// ---------------------------------------------------------------------------

/// Compute RFC 1320 MD4 digest. Internal state is zeroized before returning.
pub fn md4(input: &[u8]) -> [u8; 16] {
    let mut a: u32 = 0x6745_2301;
    let mut b: u32 = 0xefcd_ab89;
    let mut c: u32 = 0x98ba_dcfe;
    let mut d: u32 = 0x1032_5476;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let pad_len = (56usize.wrapping_sub((input.len() + 1) % 64)) % 64;
    let mut padded = Zeroizing::new(Vec::with_capacity(input.len() + 1 + pad_len + 8));
    padded.extend_from_slice(input);
    padded.push(0x80);
    let new_len = padded.len() + pad_len;
    padded.resize(new_len, 0);
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut x = Zeroizing::new([0u32; 16]);
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            x[i] = u32::from_le_bytes(*word);
        }
        let (aa, bb, cc, dd) = (a, b, c, d);

        // Round 1
        const R1_S: [u32; 4] = [3, 7, 11, 19];
        for i in 0..16 {
            let f = (b & c) | ((!b) & d);
            let t = a
                .wrapping_add(f)
                .wrapping_add(x[i])
                .rotate_left(R1_S[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }

        // Round 2
        const R2_K: [usize; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
        const R2_S: [u32; 4] = [3, 5, 9, 13];
        for i in 0..16 {
            let g = (b & c) | (b & d) | (c & d);
            let t = a
                .wrapping_add(g)
                .wrapping_add(x[R2_K[i]])
                .wrapping_add(0x5a82_7999)
                .rotate_left(R2_S[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }

        // Round 3
        const R3_K: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
        const R3_S: [u32; 4] = [3, 9, 11, 15];
        for i in 0..16 {
            let h = b ^ c ^ d;
            let t = a
                .wrapping_add(h)
                .wrapping_add(x[R3_K[i]])
                .wrapping_add(0x6ed9_eba1)
                .rotate_left(R3_S[i & 3]);
            a = d;
            d = c;
            c = b;
            b = t;
        }

        a = a.wrapping_add(aa);
        b = b.wrapping_add(bb);
        c = c.wrapping_add(cc);
        d = d.wrapping_add(dd);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a.to_le_bytes());
    out[4..8].copy_from_slice(&b.to_le_bytes());
    out[8..12].copy_from_slice(&c.to_le_bytes());
    out[12..16].copy_from_slice(&d.to_le_bytes());
    a.zeroize();
    b.zeroize();
    c.zeroize();
    d.zeroize();
    out
}

// ---------------------------------------------------------------------------
// RFC 1321 MD5 + RFC 2104 HMAC-MD5
// ---------------------------------------------------------------------------

/// Compute RFC 1321 MD5 digest. Internal state is zeroized before returning.
pub fn md5(input: &[u8]) -> [u8; 16] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0xd76a_a478, 0xe8c7_b756, 0x2420_70db, 0xc1bd_ceee,
        0xf57c_0faf, 0x4787_c62a, 0xa830_4613, 0xfd46_9501,
        0x6980_98d8, 0x8b44_f7af, 0xffff_5bb1, 0x895c_d7be,
        0x6b90_1122, 0xfd98_7193, 0xa679_438e, 0x49b4_0821,
        0xf61e_2562, 0xc040_b340, 0x265e_5a51, 0xe9b6_c7aa,
        0xd62f_105d, 0x0244_1453, 0xd8a1_e681, 0xe7d3_fbc8,
        0x21e1_cde6, 0xc337_07d6, 0xf4d5_0d87, 0x455a_14ed,
        0xa9e3_e905, 0xfcef_a3f8, 0x676f_02d9, 0x8d2a_4c8a,
        0xfffa_3942, 0x8771_f681, 0x6d9d_6122, 0xfde5_380c,
        0xa4be_ea44, 0x4bde_cfa9, 0xf6bb_4b60, 0xbebf_bc70,
        0x289b_7ec6, 0xeaa1_27fa, 0xd4ef_3085, 0x0488_1d05,
        0xd9d4_d039, 0xe6db_99e5, 0x1fa2_7cf8, 0xc4ac_5665,
        0xf429_2244, 0x432a_ff97, 0xab94_23a7, 0xfc93_a039,
        0x655b_59c3, 0x8f0c_cc92, 0xffef_f47d, 0x8584_5dd1,
        0x6fa8_7e4f, 0xfe2c_e6e0, 0xa301_4314, 0x4e08_11a1,
        0xf753_7e82, 0xbd3a_f235, 0x2ad7_d2bb, 0xeb86_d391,
    ];
    #[rustfmt::skip]
    const S: [u32; 64] = [
        7, 12, 17, 22,  7, 12, 17, 22,  7, 12, 17, 22,  7, 12, 17, 22,
        5,  9, 14, 20,  5,  9, 14, 20,  5,  9, 14, 20,  5,  9, 14, 20,
        4, 11, 16, 23,  4, 11, 16, 23,  4, 11, 16, 23,  4, 11, 16, 23,
        6, 10, 15, 21,  6, 10, 15, 21,  6, 10, 15, 21,  6, 10, 15, 21,
    ];

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let pad_len = (56usize.wrapping_sub((input.len() + 1) % 64)) % 64;
    let mut padded = Zeroizing::new(Vec::with_capacity(input.len() + 1 + pad_len + 8));
    padded.extend_from_slice(input);
    padded.push(0x80);
    let new_len = padded.len() + pad_len;
    padded.resize(new_len, 0);
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut m = Zeroizing::new([0u32; 16]);
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*word);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) & 15),
                32..=47 => (b ^ c ^ d, (3 * i + 5) & 15),
                _ => (c ^ (b | (!d)), (7 * i) & 15),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    a0.zeroize();
    b0.zeroize();
    c0.zeroize();
    d0.zeroize();
    out
}

/// Compute RFC 2104 HMAC-MD5 digest. Key material is zeroized before returning.
pub fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut key_block = Zeroizing::new([0u8; 64]);
    if key.len() > 64 {
        let h = Zeroizing::new(md5(key));
        key_block[..16].copy_from_slice(&*h);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner_buf = Zeroizing::new(Vec::with_capacity(64 + data.len()));
    for &b in key_block.iter() {
        inner_buf.push(b ^ 0x36);
    }
    inner_buf.extend_from_slice(data);
    let inner_digest = Zeroizing::new(md5(&inner_buf));

    let mut outer_buf = Zeroizing::new([0u8; 64 + 16]);
    for (dst, &b) in outer_buf[..64].iter_mut().zip(key_block.iter()) {
        *dst = b ^ 0x5c;
    }
    outer_buf[64..80].copy_from_slice(&*inner_digest);
    md5(&*outer_buf)
}

// ---------------------------------------------------------------------------
// RC4 stream cipher with automatic zeroization on Drop
// ---------------------------------------------------------------------------

/// Persistent RC4 stream cipher whose state is zeroized on drop.
pub struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    pub fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (idx, slot) in s.iter_mut().enumerate() {
            *slot = idx as u8;
        }
        if !key.is_empty() {
            let mut j = 0u8;
            for i in 0..256 {
                j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
                s.swap(i, usize::from(j));
            }
        }
        Self { s, i: 0, j: 0 }
    }

    pub fn apply_keystream(&mut self, buf: &mut [u8]) {
        for byte in buf.iter_mut() {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[usize::from(self.i)]);
            self.s.swap(usize::from(self.i), usize::from(self.j));
            let k = self.s[usize::from(
                self.s[usize::from(self.i)].wrapping_add(self.s[usize::from(self.j)]),
            )];
            *byte ^= k;
        }
    }

    pub fn process(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = input.to_vec();
        self.apply_keystream(&mut out);
        out
    }
}

impl Drop for Rc4 {
    fn drop(&mut self) {
        self.s.zeroize();
        self.i.zeroize();
        self.j.zeroize();
    }
}

impl fmt::Debug for Rc4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Rc4([REDACTED])")
    }
}

// ---------------------------------------------------------------------------
// UTF-16LE helpers
// ---------------------------------------------------------------------------

fn utf16le(s: &str) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(s.len().saturating_mul(2)));
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Compute `NTOWFv2(Passwd, User, UserDom)` per MS-NLMP §3.3.2.
///
/// Note: per spec, `user` is uppercased while `domain` retains its original case.
pub fn ntowfv2(password: &str, user: &str, domain: &str) -> Zeroizing<[u8; 16]> {
    let pw_utf16 = utf16le(password);
    let nt_hash = Zeroizing::new(md4(&pw_utf16));
    let mut identity = Zeroizing::new(String::with_capacity(user.len() + domain.len()));
    identity.push_str(&user.to_uppercase());
    identity.push_str(domain);
    let id_utf16 = utf16le(&identity);
    Zeroizing::new(hmac_md5(&*nt_hash, &id_utf16))
}

/// Compute EPA `MsvAvChannelBindings` value (`MD5(gss_channel_bindings_struct)`).
///
/// Uses `tls-server-end-point:<SHA-256(leaf_cert_der)>` per RFC 5929 §4.1 and MS-NLMP §3.1.5.1.2.
pub fn compute_channel_bindings_hash(leaf_cert_der: &[u8]) -> [u8; 16] {
    let mut sha = Sha256::new();
    sha.update(leaf_cert_der);
    let cert_hash = sha.finalize();

    const PREFIX: &[u8] = b"tls-server-end-point:";
    let app_data_len = (PREFIX.len() + cert_hash.len()) as u32;

    // gss_channel_bindings_struct: 5 x u32 LE + application_data
    let mut gss_cb = Vec::with_capacity(20 + PREFIX.len() + cert_hash.len());
    gss_cb.extend_from_slice(&0u32.to_le_bytes()); // initiator_addrtype
    gss_cb.extend_from_slice(&0u32.to_le_bytes()); // initiator_address_length
    gss_cb.extend_from_slice(&0u32.to_le_bytes()); // acceptor_addrtype
    gss_cb.extend_from_slice(&0u32.to_le_bytes()); // acceptor_address_length
    gss_cb.extend_from_slice(&app_data_len.to_le_bytes());
    gss_cb.extend_from_slice(PREFIX);
    gss_cb.extend_from_slice(&cert_hash);

    md5(&gss_cb)
}

fn current_windows_filetime() -> u64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs().saturating_add(FILETIME_UNIX_DIFF_SECS);
    let sub_ticks = u64::from(dur.subsec_nanos() / 100);
    secs.saturating_mul(FILETIME_TICKS_PER_SEC)
        .saturating_add(sub_ticks)
}

// ---------------------------------------------------------------------------
// NTLM Message Encoding / Decoding
// ---------------------------------------------------------------------------

/// Build an NTLMv2 `NEGOTIATE_MESSAGE` (Type 1).
pub fn encode_negotiate_message() -> Vec<u8> {
    let mut out = Vec::with_capacity(40);
    out.extend_from_slice(NTLMSSP_SIGNATURE);
    out.extend_from_slice(&1u32.to_le_bytes()); // MessageType = 1
    out.extend_from_slice(&CLIENT_NEGOTIATE_FLAGS.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]); // DomainNameFields
    out.extend_from_slice(&[0u8; 8]); // WorkstationFields
    out.extend_from_slice(&CLIENT_VERSION);
    out
}

/// Parsed fields from an NTLM `CHALLENGE_MESSAGE` (Type 2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChallengeMessage {
    pub negotiate_flags: u32,
    pub server_challenge: [u8; 8],
    pub target_info: Vec<u8>,
}

fn read_sec_buffer(msg: &[u8], field_offset: usize) -> Result<(usize, usize), RemoteDesktopError> {
    if field_offset.checked_add(8).is_none_or(|e| e > msg.len()) {
        return Err(RemoteDesktopError::Protocol(
            "truncated NTLM security buffer descriptor".into(),
        ));
    }
    let len = usize::from(u16::from_le_bytes([
        msg[field_offset],
        msg[field_offset + 1],
    ]));
    let offset = u32::from_le_bytes([
        msg[field_offset + 4],
        msg[field_offset + 5],
        msg[field_offset + 6],
        msg[field_offset + 7],
    ]) as usize;
    if len == 0 {
        return Ok((0, 0));
    }
    let end = offset
        .checked_add(len)
        .filter(|&e| e <= msg.len())
        .ok_or_else(|| RemoteDesktopError::Protocol("NTLM security buffer out of bounds".into()))?;
    Ok((offset, end))
}

/// Parse and strictly validate an NTLM `CHALLENGE_MESSAGE` (Type 2).
///
/// Refuses weak / NTLMv1 downgrade attempts lacking `EXTENDED_SESSIONSECURITY` or `128`-bit
/// encryption.
pub fn parse_challenge_message(msg: &[u8]) -> Result<ChallengeMessage, RemoteDesktopError> {
    if msg.len() < 32 {
        return Err(RemoteDesktopError::Protocol(
            "NTLM CHALLENGE_MESSAGE is too short".into(),
        ));
    }
    if &msg[0..8] != NTLMSSP_SIGNATURE {
        return Err(RemoteDesktopError::Protocol(
            "invalid NTLM signature in CHALLENGE_MESSAGE".into(),
        ));
    }
    let msg_type = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
    if msg_type != 2 {
        return Err(RemoteDesktopError::Protocol(format!(
            "expected NTLM CHALLENGE_MESSAGE (2), got {msg_type}"
        )));
    }
    let negotiate_flags = u32::from_le_bytes([msg[20], msg[21], msg[22], msg[23]]);

    // Refuse NTLMv1 or weak-cipher downgrade.
    if (negotiate_flags & NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY) == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "NTLM server refused Extended Session Security (NTLMv1 downgrade rejected)".into(),
        ));
    }
    if (negotiate_flags & NTLMSSP_NEGOTIATE_128) == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "NTLM server refused 128-bit session encryption".into(),
        ));
    }
    if (negotiate_flags & NTLMSSP_NEGOTIATE_SEAL) == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "NTLM server refused session sealing (encryption)".into(),
        ));
    }
    if (negotiate_flags & NTLMSSP_NEGOTIATE_UNICODE) == 0 {
        return Err(RemoteDesktopError::NegotiationFailed(
            "NTLM server refused Unicode encoding".into(),
        ));
    }

    let mut server_challenge = [0u8; 8];
    server_challenge.copy_from_slice(&msg[24..32]);

    let target_info = if (negotiate_flags & NTLMSSP_NEGOTIATE_TARGET_INFO) != 0 {
        if msg.len() < 48 {
            return Err(RemoteDesktopError::Protocol(
                "NTLM CHALLENGE_MESSAGE missing TargetInfo descriptor".into(),
            ));
        }
        let (start, end) = read_sec_buffer(msg, 40)?;
        msg[start..end].to_vec()
    } else {
        Vec::new()
    };

    Ok(ChallengeMessage {
        negotiate_flags,
        server_challenge,
        target_info,
    })
}

/// Process server `TargetInfo` AV_PAIRs: extract timestamp (if present), set `MsvAvFlags |= 0x02`
/// (MIC present), and attach `MsvAvChannelBindings` if `channel_bindings_hash` is provided.
fn augment_target_info(
    raw_target_info: &[u8],
    channel_bindings_hash: Option<[u8; 16]>,
) -> Result<(Vec<u8>, Option<u64>), RemoteDesktopError> {
    let mut pairs: Vec<(u16, Vec<u8>)> = Vec::new();
    let mut pos = 0usize;
    let mut server_timestamp: Option<u64> = None;

    while pos < raw_target_info.len() {
        if pos + 4 > raw_target_info.len() {
            return Err(RemoteDesktopError::Protocol(
                "truncated AV_PAIR header in NTLM TargetInfo".into(),
            ));
        }
        let av_id = u16::from_le_bytes([raw_target_info[pos], raw_target_info[pos + 1]]);
        let av_len = usize::from(u16::from_le_bytes([
            raw_target_info[pos + 2],
            raw_target_info[pos + 3],
        ]));
        pos += 4;
        if av_id == MSV_AV_EOL {
            break;
        }
        let end = pos
            .checked_add(av_len)
            .filter(|&e| e <= raw_target_info.len())
            .ok_or_else(|| {
                RemoteDesktopError::Protocol("truncated AV_PAIR value in NTLM TargetInfo".into())
            })?;
        let val = &raw_target_info[pos..end];
        pos = end;

        if av_id == MSV_AV_TIMESTAMP && val.len() == 8 {
            server_timestamp = Some(u64::from_le_bytes([
                val[0], val[1], val[2], val[3], val[4], val[5], val[6], val[7],
            ]));
        }
        if av_id == MSV_AV_CHANNEL_BINDINGS && channel_bindings_hash.is_some() {
            // Will be replaced with our computed EPA channel bindings hash.
            continue;
        }
        pairs.push((av_id, val.to_vec()));
    }

    let mut found_flags = false;
    for (av_id, val) in &mut pairs {
        if *av_id == MSV_AV_FLAGS && val.len() == 4 {
            let cur = u32::from_le_bytes([val[0], val[1], val[2], val[3]]);
            val.copy_from_slice(&(cur | MSV_AV_FLAGS_MIC_PROVIDED).to_le_bytes());
            found_flags = true;
        }
    }
    if !found_flags {
        pairs.push((
            MSV_AV_FLAGS,
            MSV_AV_FLAGS_MIC_PROVIDED.to_le_bytes().to_vec(),
        ));
    }
    if let Some(cb_hash) = channel_bindings_hash {
        pairs.push((MSV_AV_CHANNEL_BINDINGS, cb_hash.to_vec()));
    }

    let mut out = Vec::with_capacity(raw_target_info.len() + 32);
    for (av_id, val) in pairs {
        let len_u16 = u16::try_from(val.len())
            .map_err(|_| RemoteDesktopError::Protocol("NTLM AV_PAIR exceeds u16 length".into()))?;
        out.extend_from_slice(&av_id.to_le_bytes());
        out.extend_from_slice(&len_u16.to_le_bytes());
        out.extend_from_slice(&val);
    }
    out.extend_from_slice(&MSV_AV_EOL.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok((out, server_timestamp))
}

fn derive_directional_key(exported_session_key: &[u8; 16], magic: &[u8]) -> Zeroizing<[u8; 16]> {
    let mut buf = Zeroizing::new(Vec::with_capacity(16 + magic.len()));
    buf.extend_from_slice(exported_session_key);
    buf.extend_from_slice(magic);
    Zeroizing::new(md5(&buf))
}

/// Active NTLM cryptographic session holding directional signing keys and persistent RC4
/// sealing streams. All key material is zeroized on drop.
pub struct NtlmSession {
    client_signing_key: Zeroizing<[u8; 16]>,
    server_signing_key: Zeroizing<[u8; 16]>,
    client_seal_rc4: Rc4,
    server_seal_rc4: Rc4,
    client_seq: u32,
    server_seq: u32,
    key_exch: bool,
}

impl NtlmSession {
    /// Construct directional keys and persistent RC4 streams from `exported_session_key`.
    pub fn from_exported_session_key(exported_session_key: &[u8; 16], key_exch: bool) -> Self {
        let client_signing_key = derive_directional_key(exported_session_key, CLIENT_SIGNING_MAGIC);
        let server_signing_key = derive_directional_key(exported_session_key, SERVER_SIGNING_MAGIC);
        let client_sealing_key = derive_directional_key(exported_session_key, CLIENT_SEALING_MAGIC);
        let server_sealing_key = derive_directional_key(exported_session_key, SERVER_SEALING_MAGIC);
        let client_seal_rc4 = Rc4::new(&*client_sealing_key);
        let server_seal_rc4 = Rc4::new(&*server_sealing_key);
        Self {
            client_signing_key,
            server_signing_key,
            client_seal_rc4,
            server_seal_rc4,
            client_seq: 0,
            server_seq: 0,
            key_exch,
        }
    }

    /// `NTLM_Seal` (`GSS_WrapEx` / MS-NLMP §3.4.3 + §3.4.4) for client -> server messages.
    ///
    /// Returns `16-byte NTLMSSP_MESSAGE_SIGNATURE || ciphertext`.
    /// Maintains continuous `client_seal_rc4` keystream across sequential calls (`pubKeyAuth`
    /// seq 0 -> `authInfo` seq 1).
    pub fn seal(&mut self, plaintext: &[u8]) -> Vec<u8> {
        // 1. Encrypt message with persistent client sealing keystream FIRST.
        let ciphertext = self.client_seal_rc4.process(plaintext);

        // 2. Compute HMAC-MD5(ClientSigningKey, seq_num_le || plaintext)[0..8].
        let seq_bytes = self.client_seq.to_le_bytes();
        let mut mac_input = Zeroizing::new(Vec::with_capacity(4 + plaintext.len()));
        mac_input.extend_from_slice(&seq_bytes);
        mac_input.extend_from_slice(plaintext);
        let full_mac = Zeroizing::new(hmac_md5(&*self.client_signing_key, &mac_input));
        let mut checksum = [0u8; 8];
        checksum.copy_from_slice(&full_mac[0..8]);

        // 3. If KEY_EXCH is negotiated, encrypt the 8-byte checksum with the SAME RC4 stream.
        if self.key_exch {
            self.client_seal_rc4.apply_keystream(&mut checksum);
        }

        let mut out = Vec::with_capacity(16 + ciphertext.len());
        out.extend_from_slice(&1u32.to_le_bytes()); // Version = 1
        out.extend_from_slice(&checksum);
        out.extend_from_slice(&seq_bytes);
        out.extend_from_slice(&ciphertext);

        self.client_seq = self.client_seq.wrapping_add(1);
        out
    }

    /// `NTLM_Unseal` (`GSS_UnwrapEx` / MS-NLMP §3.4.3 + §3.4.4) for server -> client messages.
    ///
    /// Performs constant-time MAC verification before returning plaintext.
    pub fn unseal(&mut self, wrapped: &[u8]) -> Result<Zeroizing<Vec<u8>>, RemoteDesktopError> {
        if wrapped.len() < 16 {
            return Err(RemoteDesktopError::AuthFailed(
                "truncated NTLM sealed message".into(),
            ));
        }
        let version = u32::from_le_bytes([wrapped[0], wrapped[1], wrapped[2], wrapped[3]]);
        if version != 1 {
            return Err(RemoteDesktopError::AuthFailed(format!(
                "unsupported NTLM signature version {version}"
            )));
        }
        let sig_checksum = &wrapped[4..12];
        let sig_seq = u32::from_le_bytes([wrapped[12], wrapped[13], wrapped[14], wrapped[15]]);
        if sig_seq != self.server_seq {
            return Err(RemoteDesktopError::AuthFailed(
                "NTLM sealed message sequence number mismatch".into(),
            ));
        }

        // 1. Decrypt ciphertext FIRST with persistent server sealing keystream.
        let mut plaintext = Zeroizing::new(wrapped[16..].to_vec());
        self.server_seal_rc4.apply_keystream(&mut plaintext);

        // 2. Compute expected HMAC-MD5(ServerSigningKey, seq_num_le || plaintext)[0..8].
        let seq_bytes = self.server_seq.to_le_bytes();
        let mut mac_input = Zeroizing::new(Vec::with_capacity(4 + plaintext.len()));
        mac_input.extend_from_slice(&seq_bytes);
        mac_input.extend_from_slice(&plaintext);
        let full_mac = Zeroizing::new(hmac_md5(&*self.server_signing_key, &mac_input));
        let mut expected_checksum = [0u8; 8];
        expected_checksum.copy_from_slice(&full_mac[0..8]);

        // 3. Encrypt expected checksum if KEY_EXCH is negotiated.
        if self.key_exch {
            self.server_seal_rc4.apply_keystream(&mut expected_checksum);
        }

        // 4. Constant-time MAC verification.
        if !ct_eq(sig_checksum, &expected_checksum) {
            return Err(RemoteDesktopError::AuthFailed(
                "NTLM sealed message MAC verification failed".into(),
            ));
        }

        self.server_seq = self.server_seq.wrapping_add(1);
        Ok(plaintext)
    }

    #[cfg(test)]
    pub(crate) fn seal_as_server(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let ciphertext = self.server_seal_rc4.process(plaintext);
        let seq_bytes = self.server_seq.to_le_bytes();
        let mut mac_input = Zeroizing::new(Vec::with_capacity(4 + plaintext.len()));
        mac_input.extend_from_slice(&seq_bytes);
        mac_input.extend_from_slice(plaintext);
        let full_mac = Zeroizing::new(hmac_md5(&*self.server_signing_key, &mac_input));
        let mut checksum = [0u8; 8];
        checksum.copy_from_slice(&full_mac[0..8]);
        if self.key_exch {
            self.server_seal_rc4.apply_keystream(&mut checksum);
        }
        let mut out = Vec::with_capacity(16 + ciphertext.len());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&checksum);
        out.extend_from_slice(&seq_bytes);
        out.extend_from_slice(&ciphertext);
        self.server_seq = self.server_seq.wrapping_add(1);
        out
    }

    #[cfg(test)]
    pub(crate) fn unseal_as_server(
        &mut self,
        wrapped: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, RemoteDesktopError> {
        if wrapped.len() < 16 {
            return Err(RemoteDesktopError::AuthFailed("truncated sealed".into()));
        }
        let sig_checksum = &wrapped[4..12];
        let sig_seq = u32::from_le_bytes([wrapped[12], wrapped[13], wrapped[14], wrapped[15]]);
        if sig_seq != self.client_seq {
            return Err(RemoteDesktopError::AuthFailed("seq mismatch".into()));
        }
        let mut plaintext = Zeroizing::new(wrapped[16..].to_vec());
        self.client_seal_rc4.apply_keystream(&mut plaintext);
        let seq_bytes = self.client_seq.to_le_bytes();
        let mut mac_input = Zeroizing::new(Vec::with_capacity(4 + plaintext.len()));
        mac_input.extend_from_slice(&seq_bytes);
        mac_input.extend_from_slice(&plaintext);
        let full_mac = Zeroizing::new(hmac_md5(&*self.client_signing_key, &mac_input));
        let mut expected = [0u8; 8];
        expected.copy_from_slice(&full_mac[0..8]);
        if self.key_exch {
            self.client_seal_rc4.apply_keystream(&mut expected);
        }
        if !ct_eq(sig_checksum, &expected) {
            return Err(RemoteDesktopError::AuthFailed("MAC mismatch".into()));
        }
        self.client_seq = self.client_seq.wrapping_add(1);
        Ok(plaintext)
    }
}

impl fmt::Debug for NtlmSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NtlmSession")
            .field("client_seq", &self.client_seq)
            .field("server_seq", &self.server_seq)
            .field("key_exch", &self.key_exch)
            .finish_non_exhaustive()
    }
}

fn push_sec_buffer_desc(out: &mut Vec<u8>, len: usize, offset: usize) {
    let len_u16 = len as u16;
    out.extend_from_slice(&len_u16.to_le_bytes());
    out.extend_from_slice(&len_u16.to_le_bytes());
    out.extend_from_slice(&(offset as u32).to_le_bytes());
}

/// Build an NTLMv2 `AUTHENTICATE_MESSAGE` (Type 3) with MIC and EPA channel bindings, returning
/// both the encoded message and the initialized [`NtlmSession`].
pub fn build_authenticate_message(
    negotiate_msg: &[u8],
    challenge_msg_raw: &[u8],
    domain: &str,
    user: &str,
    password: &str,
    leaf_cert_der: Option<&[u8]>,
) -> Result<(Vec<u8>, NtlmSession), RemoteDesktopError> {
    let mut client_challenge = [0u8; 8];
    getrandom::fill(&mut client_challenge)
        .map_err(|e| RemoteDesktopError::Io(format!("CSPRNG failure: {e}")))?;
    let mut random_session_key = Zeroizing::new([0u8; 16]);
    getrandom::fill(&mut *random_session_key)
        .map_err(|e| RemoteDesktopError::Io(format!("CSPRNG failure: {e}")))?;
    let fallback_time = current_windows_filetime();

    build_authenticate_message_deterministic(
        negotiate_msg,
        challenge_msg_raw,
        domain,
        user,
        password,
        leaf_cert_der,
        client_challenge,
        &random_session_key,
        fallback_time,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_authenticate_message_deterministic(
    negotiate_msg: &[u8],
    challenge_msg_raw: &[u8],
    domain: &str,
    user: &str,
    password: &str,
    leaf_cert_der: Option<&[u8]>,
    client_challenge: [u8; 8],
    random_session_key: &[u8; 16],
    fallback_time: u64,
) -> Result<(Vec<u8>, NtlmSession), RemoteDesktopError> {
    let challenge = parse_challenge_message(challenge_msg_raw)?;

    let cb_hash = leaf_cert_der.map(compute_channel_bindings_hash);
    let (target_info_mod, server_ts) = augment_target_info(&challenge.target_info, cb_hash)?;
    let timestamp = server_ts.unwrap_or(fallback_time);

    // 1. NTLMv2 Response (MS-NLMP §3.3.2)
    let response_key_nt = ntowfv2(password, user, domain);

    // temp = 0x01 || 0x01 || Z(6) || Time || ClientChallenge || Z(4) || AvPairs || Z(4)
    let mut temp = Vec::with_capacity(28 + target_info_mod.len() + 4);
    temp.push(0x01); // RespType
    temp.push(0x01); // HiRespType
    temp.extend_from_slice(&[0u8; 6]); // Reserved1 (2) + Reserved2 (4)
    temp.extend_from_slice(&timestamp.to_le_bytes());
    temp.extend_from_slice(&client_challenge);
    temp.extend_from_slice(&[0u8; 4]); // Reserved3
    temp.extend_from_slice(&target_info_mod);
    temp.extend_from_slice(&[0u8; 4]); // Reserved4

    let mut nt_proof_input = Vec::with_capacity(8 + temp.len());
    nt_proof_input.extend_from_slice(&challenge.server_challenge);
    nt_proof_input.extend_from_slice(&temp);
    let nt_proof_str = hmac_md5(&*response_key_nt, &nt_proof_input);

    let mut nt_response = Vec::with_capacity(16 + temp.len());
    nt_response.extend_from_slice(&nt_proof_str);
    nt_response.extend_from_slice(&temp);

    // Per MS-NLMP §3.1.5.1.2: if MsvAvTimestamp was provided by the server, LmChallengeResponse
    // MUST be 24 zero bytes.
    let lm_response = if server_ts.is_some() {
        vec![0u8; 24]
    } else {
        let mut lm_in = [0u8; 16];
        lm_in[0..8].copy_from_slice(&challenge.server_challenge);
        lm_in[8..16].copy_from_slice(&client_challenge);
        let lm_mac = hmac_md5(&*response_key_nt, &lm_in);
        let mut lm = Vec::with_capacity(24);
        lm.extend_from_slice(&lm_mac);
        lm.extend_from_slice(&client_challenge);
        lm
    };

    // 2. SessionBaseKey -> ExportedSessionKey + EncryptedRandomSessionKey
    let session_base_key = Zeroizing::new(hmac_md5(&*response_key_nt, &nt_proof_str));
    let key_exch = (challenge.negotiate_flags & NTLMSSP_NEGOTIATE_KEY_EXCH) != 0;
    let (exported_session_key, encrypted_random_session_key) = if key_exch {
        let mut rc4 = Rc4::new(&*session_base_key);
        let enc = rc4.process(random_session_key);
        (Zeroizing::new(*random_session_key), enc)
    } else {
        (Zeroizing::new(*session_base_key), Vec::new())
    };

    // 3. Agreed flags
    let mut flags = CLIENT_NEGOTIATE_FLAGS & challenge.negotiate_flags;
    flags |= NTLMSSP_NEGOTIATE_UNICODE
        | NTLMSSP_NEGOTIATE_SIGN
        | NTLMSSP_NEGOTIATE_SEAL
        | NTLMSSP_NEGOTIATE_NTLM
        | NTLMSSP_NEGOTIATE_ALWAYS_SIGN
        | NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY
        | NTLMSSP_NEGOTIATE_128
        | NTLMSSP_NEGOTIATE_VERSION;
    if !target_info_mod.is_empty() {
        flags |= NTLMSSP_NEGOTIATE_TARGET_INFO;
    }

    let domain_bytes = utf16le(domain);
    let user_bytes = utf16le(user);
    let workstation_bytes = utf16le("");

    // Header: 64 bytes base + 8 bytes Version + 16 bytes MIC = 88 bytes
    let header_len = 88usize;
    let domain_off = header_len;
    let user_off = domain_off + domain_bytes.len();
    let ws_off = user_off + user_bytes.len();
    let lm_off = ws_off + workstation_bytes.len();
    let nt_off = lm_off + lm_response.len();
    let key_off = nt_off + nt_response.len();
    let total_len = key_off + encrypted_random_session_key.len();

    if total_len > 65_000 {
        return Err(RemoteDesktopError::Protocol(
            "NTLM AUTHENTICATE_MESSAGE exceeds maximum length".into(),
        ));
    }

    let mut auth_msg = Vec::with_capacity(total_len);
    auth_msg.extend_from_slice(NTLMSSP_SIGNATURE);
    auth_msg.extend_from_slice(&3u32.to_le_bytes()); // MessageType = 3
    push_sec_buffer_desc(&mut auth_msg, lm_response.len(), lm_off);
    push_sec_buffer_desc(&mut auth_msg, nt_response.len(), nt_off);
    push_sec_buffer_desc(&mut auth_msg, domain_bytes.len(), domain_off);
    push_sec_buffer_desc(&mut auth_msg, user_bytes.len(), user_off);
    push_sec_buffer_desc(&mut auth_msg, workstation_bytes.len(), ws_off);
    push_sec_buffer_desc(&mut auth_msg, encrypted_random_session_key.len(), key_off);
    auth_msg.extend_from_slice(&flags.to_le_bytes());
    auth_msg.extend_from_slice(&CLIENT_VERSION);
    auth_msg.extend_from_slice(&[0u8; 16]); // MIC placeholder (bytes 72..88)

    auth_msg.extend_from_slice(&domain_bytes);
    auth_msg.extend_from_slice(&user_bytes);
    auth_msg.extend_from_slice(&workstation_bytes);
    auth_msg.extend_from_slice(&lm_response);
    auth_msg.extend_from_slice(&nt_response);
    auth_msg.extend_from_slice(&encrypted_random_session_key);

    // 4. Compute MIC = HMAC_MD5(ExportedSessionKey, NEGOTIATE || CHALLENGE || AUTHENTICATE_with_zero_MIC)
    let mut mic_input =
        Vec::with_capacity(negotiate_msg.len() + challenge_msg_raw.len() + auth_msg.len());
    mic_input.extend_from_slice(negotiate_msg);
    mic_input.extend_from_slice(challenge_msg_raw);
    mic_input.extend_from_slice(&auth_msg);
    let mic = hmac_md5(&*exported_session_key, &mic_input);
    auth_msg[72..88].copy_from_slice(&mic);

    let session = NtlmSession::from_exported_session_key(&exported_session_key, key_exch);
    Ok((auth_msg, session))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    #[test]
    fn rfc1320_md4_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            (b"a", "bde52cb31de33e46245e05fbdbd6fb24"),
            (b"abc", "a448017aaf21d8525fc10ae87aa6729d"),
            (b"message digest", "d9130a8164549fe818874806e1c7014b"),
            (
                b"abcdefghijklmnopqrstuvwxyz",
                "d79e1c308aa5bbcdeea8ed63df412da9",
            ),
            (
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "043f8582f241db351ce627e153e7f0e4",
            ),
            (
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "e33b4ddc9c38f2199c3e7b164fcc0536",
            ),
        ];
        for (input, expected) in vectors {
            assert_eq!(hex(&md4(input)), *expected);
        }
    }

    #[test]
    fn rfc1321_md5_vectors() {
        let vectors: &[(&[u8], &str)] = &[
            (b"", "d41d8cd98f00b204e9800998ecf8427e"),
            (b"a", "0cc175b9c0f1b6a831c399e269772661"),
            (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
            (b"message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                b"abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ];
        for (input, expected) in vectors {
            assert_eq!(hex(&md5(input)), *expected);
        }
    }

    #[test]
    fn rfc2202_hmac_md5_vectors() {
        // Test Case 1
        assert_eq!(
            hex(&hmac_md5(&[0x0b; 16], b"Hi There")),
            "9294727a3638bb1c13f48ef8158bfc9d"
        );
        // Test Case 2
        assert_eq!(
            hex(&hmac_md5(b"Jefe", b"what do ya want for nothing?")),
            "750c783e6ab0b503eaa86e310a5db738"
        );
        // Test Case 3
        assert_eq!(
            hex(&hmac_md5(&[0xaa; 16], &[0xdd; 50])),
            "56be34521d144c88dbb8c733f0e8b3f6"
        );
        // Test Case 6 (key > 64 bytes)
        assert_eq!(
            hex(&hmac_md5(
                &[0xaa; 80],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "6b1ab7fe4bd7bf8f0b62e6ce61b9d0cd"
        );
    }

    #[test]
    fn ms_nlmp_4_2_4_ntlmv2_and_seal_vectors() {
        // MS-NLMP §4.2.4 common values:
        // User = "User", Domain = "Domain", Password = "Password"
        // NTOWFv2 = 0c 86 8a 40 3b fd 7a 93 a3 00 1e f2 2e f0 2e 3f
        let key_nt = ntowfv2("Password", "User", "Domain");
        assert_eq!(hex(&*key_nt), "0c868a403bfd7a93a3001ef22ef02e3f");

        // MS-NLMP §4.2.4.1.2 / §4.2.4.2.1:
        // ServerChallenge = 0123456789abcdef, ClientChallenge = aaaaaaaaaaaaaaaa, Time = 0
        // TargetInfo: MsvAvNbDomainName("Domain") + MsvAvNbComputerName("Server") + MsvAvEOL
        let server_challenge = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
        let client_challenge = [0xaa; 8];
        let mut av_pairs = Vec::new();
        // AvId = 2 (MsvAvNbDomainName), "Domain" UTF-16LE
        av_pairs.extend_from_slice(&2u16.to_le_bytes());
        av_pairs.extend_from_slice(&12u16.to_le_bytes());
        av_pairs.extend_from_slice(&utf16le("Domain"));
        // AvId = 1 (MsvAvNbComputerName), "Server" UTF-16LE
        av_pairs.extend_from_slice(&1u16.to_le_bytes());
        av_pairs.extend_from_slice(&12u16.to_le_bytes());
        av_pairs.extend_from_slice(&utf16le("Server"));
        // AvId = 0 (MsvAvEOL)
        av_pairs.extend_from_slice(&[0, 0, 0, 0]);

        let mut temp = Vec::new();
        temp.extend_from_slice(&[0x01, 0x01, 0, 0, 0, 0, 0, 0]);
        temp.extend_from_slice(&[0u8; 8]); // Time = 0
        temp.extend_from_slice(&client_challenge);
        temp.extend_from_slice(&[0u8; 4]);
        temp.extend_from_slice(&av_pairs);
        temp.extend_from_slice(&[0u8; 4]);

        let mut proof_in = Vec::new();
        proof_in.extend_from_slice(&server_challenge);
        proof_in.extend_from_slice(&temp);
        let nt_proof_str = hmac_md5(&*key_nt, &proof_in);
        assert_eq!(hex(&nt_proof_str), "68cd0ab851e51c96aabc927bebef6a1c");

        let session_base_key = hmac_md5(&*key_nt, &nt_proof_str);
        assert_eq!(hex(&session_base_key), "8de40ccadbc14a82f15cb0ad0de95ca3");

        // MS-NLMP §4.2.4.2.3 EncryptedRandomSessionKey with RandomSessionKey = 0x55 * 16
        let random_key = [0x55u8; 16];
        let mut rc4 = Rc4::new(&session_base_key);
        let enc_key = rc4.process(&random_key);
        assert_eq!(hex(&enc_key), "c5dad2544fc9799094ce1ce90bc9d03e");

        // MS-NLMP §4.2.4.4 Signing & Sealing keys (ExportedSessionKey = 0x55 * 16)
        let mut client = NtlmSession::from_exported_session_key(&random_key, true);
        let mut server = NtlmSession::from_exported_session_key(&random_key, true);
        assert_eq!(
            hex(&*client.client_signing_key),
            "4788dc861b4782f35d43fd98fe1a2d39"
        );
        // Plaintext = UTF-16LE("Plaintext")
        let pt = utf16le("Plaintext");
        let sealed0 = client.seal(&pt);
        // MS-NLMP §4.2.4.4: ciphertext = 54 e5 01 65 bf 19 36 dc 99 60 20 c1 81 1b 0f 06 fb 5f
        assert_eq!(hex(&sealed0[16..]), "54e50165bf1936dc996020c1811b0f06fb5f");
        // Signature = 01000000 7fb38ec5 c55d4976 00000000
        assert_eq!(hex(&sealed0[0..16]), "010000007fb38ec5c55d497600000000");

        // Verify server unseal of msg 0 AND continuous RC4 stream continuity on msg 1
        assert_eq!(&*server.unseal_as_server(&sealed0).unwrap(), &*pt);
        let msg1 = b"second sealed CredSSP authInfo payload";
        let sealed1 = client.seal(msg1);
        assert_eq!(
            u32::from_le_bytes([sealed1[12], sealed1[13], sealed1[14], sealed1[15]]),
            1
        );
        assert_eq!(&*server.unseal_as_server(&sealed1).unwrap(), msg1);

        // Tampered ciphertext must fail MAC verification
        let mut tampered = client.seal(b"secret");
        tampered[16] ^= 0x01;
        assert!(server.unseal_as_server(&tampered).is_err());
    }

    fn build_mock_challenge(flags: u32, target_info: &[u8]) -> Vec<u8> {
        let mut msg = Vec::new();
        msg.extend_from_slice(NTLMSSP_SIGNATURE);
        msg.extend_from_slice(&2u32.to_le_bytes()); // Type 2
        push_sec_buffer_desc(&mut msg, 0, 56); // TargetName
        msg.extend_from_slice(&flags.to_le_bytes());
        msg.extend_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]); // ServerChallenge
        msg.extend_from_slice(&[0u8; 8]); // Reserved
        push_sec_buffer_desc(&mut msg, target_info.len(), 56);
        msg.extend_from_slice(&CLIENT_VERSION);
        msg.extend_from_slice(target_info);
        msg
    }

    #[test]
    fn refuses_ntlmv1_and_weak_cipher_downgrade() {
        let no_ess = build_mock_challenge(
            CLIENT_NEGOTIATE_FLAGS & !NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY,
            &[],
        );
        let err = parse_challenge_message(&no_ess).unwrap_err();
        assert!(err.to_string().contains("NTLMv1"), "{err}");

        let no_128 = build_mock_challenge(CLIENT_NEGOTIATE_FLAGS & !NTLMSSP_NEGOTIATE_128, &[]);
        let err2 = parse_challenge_message(&no_128).unwrap_err();
        assert!(err2.to_string().contains("128-bit"), "{err2}");

        let no_seal = build_mock_challenge(CLIENT_NEGOTIATE_FLAGS & !NTLMSSP_NEGOTIATE_SEAL, &[]);
        let err3 = parse_challenge_message(&no_seal).unwrap_err();
        assert!(err3.to_string().contains("sealing"), "{err3}");
    }

    #[test]
    fn authenticate_message_includes_mic_and_epa_channel_bindings() {
        let neg = encode_negotiate_message();
        let mut ti = Vec::new();
        // MsvAvTimestamp
        ti.extend_from_slice(&MSV_AV_TIMESTAMP.to_le_bytes());
        ti.extend_from_slice(&8u16.to_le_bytes());
        ti.extend_from_slice(&0x01DB_0000_0000_0000u64.to_le_bytes());
        ti.extend_from_slice(&[0, 0, 0, 0]);
        let chal = build_mock_challenge(CLIENT_NEGOTIATE_FLAGS, &ti);

        let fake_cert = b"mock-x509-leaf-cert-der";
        let random_key = [0x42u8; 16];
        let (auth, _sess) = build_authenticate_message_deterministic(
            &neg,
            &chal,
            "CORP",
            "alice",
            "Password123!",
            Some(fake_cert),
            [0x11; 8],
            &random_key,
            0,
        )
        .unwrap();

        // Verify MIC at [72..88]
        let sent_mic = &auth[72..88];
        let mut auth_zero_mic = auth.clone();
        auth_zero_mic[72..88].fill(0);
        let mut mic_in = Vec::new();
        mic_in.extend_from_slice(&neg);
        mic_in.extend_from_slice(&chal);
        mic_in.extend_from_slice(&auth_zero_mic);
        let expected_mic = hmac_md5(&random_key, &mic_in);
        assert_eq!(sent_mic, &expected_mic);

        // Verify EPA channel bindings hash is present in NtChallengeResponse
        let expected_cb = compute_channel_bindings_hash(fake_cert);
        assert!(auth.windows(16).any(|w| w == expected_cb));

        // Verify LmChallengeResponse is 24 zero bytes when MsvAvTimestamp was present
        let (lm_s, lm_e) = read_sec_buffer(&auth, 12).unwrap();
        assert_eq!(&auth[lm_s..lm_e], &[0u8; 24]);
    }
}
