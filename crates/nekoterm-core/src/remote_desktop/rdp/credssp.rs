//! Pure-Rust CredSSP (`MS-CSSP`, v6 with v2–v4 fallback) and minimal SPNEGO (`MS-SPNG`)
//! over NTLMv2 for RDP Network Level Authentication (NLA).
//!
//! Security properties:
//! - Strictly bounded ASN.1 DER decoder (`MAX_CREDSSP_PDU = 64 KiB`, `MAX_ASN1_DEPTH = 8`),
//!   rejecting indefinite lengths and non-canonical encodings.
//! - Extracts the raw X.509 `SubjectPublicKey` BIT STRING value octets (verifying unused-bits
//!   == `0x00`) rather than the outer `SubjectPublicKeyInfo`.
//! - Verifies the server's `pubKeyAuth` hash in constant time BEFORE ever encrypting or
//!   transmitting `authInfo` (`TSCredentials` / `TSPasswordCreds`).
//! - Zeroizes all credentials, UTF-16LE encodings, and NTLM session keys on return.

use super::ntlm::{
    NTLMSSP_SIGNATURE, NtlmSession, build_authenticate_message, ct_eq, encode_negotiate_message,
};
use crate::remote_desktop::RemoteDesktopError;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

/// Maximum CredSSP `TSRequest` PDU size accepted on the wire (64 KiB).
pub const MAX_CREDSSP_PDU: usize = 65_536;
/// Maximum ASN.1 DER nesting depth accepted by the CredSSP/SPNEGO/X.509 parser.
const MAX_ASN1_DEPTH: usize = 8;

/// SPNEGO OID `1.3.6.1.5.5.2`.
const OID_SPNEGO: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x02];
/// NTLMSSP OID `1.3.6.1.4.1.311.2.2.10`.
const OID_NTLMSSP: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x02, 0x0a];

/// MS-CSSP §3.1.5 v5/v6 magic strings (including trailing NUL byte).
const CLIENT_TO_SERVER_MAGIC: &[u8] = b"CredSSP Client-To-Server Binding Hash\0";
const SERVER_TO_CLIENT_MAGIC: &[u8] = b"CredSSP Server-To-Client Binding Hash\0";

// NTSTATUS / SSPI error codes returned in TSRequest.errorCode
pub const STATUS_LOGON_FAILURE: u32 = 0xC000_006D;
pub const STATUS_WRONG_PASSWORD: u32 = 0xC000_006A;
pub const STATUS_ACCOUNT_DISABLED: u32 = 0xC000_0072;
pub const STATUS_ACCOUNT_LOCKED_OUT: u32 = 0xC000_0234;
pub const STATUS_PASSWORD_EXPIRED: u32 = 0xC000_0071;
pub const STATUS_NO_LOGON_SERVERS: u32 = 0xC000_005E;
pub const SEC_E_UNSUPPORTED_FUNCTION: u32 = 0x8009_0302;

/// Split an RDP `(domain, user)` pair into `(ntlm_domain, ntlm_user)` following Windows rules:
/// 1. Non-empty explicit `domain` wins verbatim.
/// 2. `DOMAIN\user` splits at the first `\`; `.\user` maps to local empty domain `("", user)`.
/// 3. UPN (`alice@corp.local`) or bare username stays in `user` with an empty `domain`.
pub fn split_rdp_identity(domain: Option<&str>, user: &str) -> (String, String) {
    let trimmed_user = user.trim();
    if let Some(d) = domain.map(str::trim).filter(|d| !d.is_empty()) {
        return (d.to_string(), trimmed_user.to_string());
    }
    if let Some((dom, usr)) = trimmed_user.split_once('\\') {
        if dom == "." {
            return (String::new(), usr.to_string());
        }
        return (dom.to_string(), usr.to_string());
    }
    (String::new(), trimmed_user.to_string())
}

/// Map a CredSSP `TSRequest.errorCode` (NTSTATUS / SSPI HRESULT) to a plain error.
pub fn map_credssp_error_code(code: u32) -> RemoteDesktopError {
    match code {
        STATUS_LOGON_FAILURE => {
            RemoteDesktopError::AuthFailed("Invalid username or password".into())
        }
        STATUS_WRONG_PASSWORD => RemoteDesktopError::AuthFailed("Incorrect password".into()),
        STATUS_ACCOUNT_DISABLED => RemoteDesktopError::AuthFailed("Account is disabled".into()),
        STATUS_ACCOUNT_LOCKED_OUT => RemoteDesktopError::AuthFailed("Account is locked out".into()),
        STATUS_PASSWORD_EXPIRED => RemoteDesktopError::AuthFailed("Password has expired".into()),
        STATUS_NO_LOGON_SERVERS => RemoteDesktopError::AuthFailed(
            "No logon servers available to verify credentials".into(),
        ),
        SEC_E_UNSUPPORTED_FUNCTION => RemoteDesktopError::NegotiationFailed(
            "Server rejected CredSSP authentication mechanism".into(),
        ),
        other => RemoteDesktopError::AuthFailed(format!(
            "CredSSP authentication failed (code 0x{other:08x})"
        )),
    }
}

// ---------------------------------------------------------------------------
// Strict Bounded ASN.1 DER Encoder & Decoder
// ---------------------------------------------------------------------------

fn der_push_len(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x83);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    der_push_len(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

fn der_tlv_zeroizing(tag: u8, body: &[u8]) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(5 + body.len()));
    out.push(tag);
    der_push_len(&mut out, body.len());
    out.extend_from_slice(body);
    out
}

fn der_integer_u32(val: u32) -> Vec<u8> {
    let be = val.to_be_bytes();
    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(3);
    let mut bytes = Vec::with_capacity(5);
    if (be[first_nz] & 0x80) != 0 {
        bytes.push(0x00);
    }
    bytes.extend_from_slice(&be[first_nz..]);
    der_tlv(0x02, &bytes)
}

fn der_octet_string(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x04, bytes)
}

fn der_oid(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

fn der_sequence(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut body = Vec::with_capacity(total);
    for p in parts {
        body.extend_from_slice(p);
    }
    der_tlv(0x30, &body)
}

fn der_ctx(idx: u8, inner: &[u8]) -> Vec<u8> {
    der_tlv(0xA0 | (idx & 0x1F), inner)
}

pub(super) fn der_read_tlv<'a>(
    input: &'a [u8],
    pos: &mut usize,
    depth: usize,
) -> Result<(u8, &'a [u8]), RemoteDesktopError> {
    if depth > MAX_ASN1_DEPTH {
        return Err(RemoteDesktopError::Protocol(
            "ASN.1 DER nesting depth exceeded".into(),
        ));
    }
    if *pos >= input.len() {
        return Err(RemoteDesktopError::Protocol(
            "truncated ASN.1 DER tag".into(),
        ));
    }
    let tag = input[*pos];
    *pos += 1;
    if *pos >= input.len() {
        return Err(RemoteDesktopError::Protocol(
            "truncated ASN.1 DER length".into(),
        ));
    }
    let b = input[*pos];
    *pos += 1;
    let len = if (b & 0x80) == 0 {
        usize::from(b)
    } else {
        let count = usize::from(b & 0x7F);
        if count == 0 || count > 3 {
            return Err(RemoteDesktopError::Protocol(
                "invalid or indefinite ASN.1 DER length".into(),
            ));
        }
        if pos.checked_add(count).is_none_or(|e| e > input.len()) {
            return Err(RemoteDesktopError::Protocol(
                "truncated ASN.1 DER long length".into(),
            ));
        }
        let mut val = 0usize;
        for i in 0..count {
            let oct = input[*pos + i];
            // Reject non-canonical leading zero byte.
            if i == 0 && oct == 0 {
                return Err(RemoteDesktopError::Protocol(
                    "non-canonical ASN.1 DER length".into(),
                ));
            }
            val = (val << 8) | usize::from(oct);
        }
        *pos += count;
        // Reject long form when short form (< 128) would have sufficed.
        if val < 0x80 {
            return Err(RemoteDesktopError::Protocol(
                "non-minimal ASN.1 DER length".into(),
            ));
        }
        val
    };
    if len > MAX_CREDSSP_PDU {
        return Err(RemoteDesktopError::Protocol(
            "ASN.1 DER element exceeds CredSSP PDU limit".into(),
        ));
    }
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= input.len())
        .ok_or_else(|| RemoteDesktopError::Protocol("truncated ASN.1 DER value".into()))?;
    let val = &input[*pos..end];
    *pos = end;
    Ok((tag, val))
}

fn der_parse_unsigned_u32(val: &[u8]) -> Result<u32, RemoteDesktopError> {
    if val.is_empty() || val.len() > 5 {
        return Err(RemoteDesktopError::Protocol(
            "invalid unsigned ASN.1 INTEGER length".into(),
        ));
    }
    if (val[0] & 0x80) != 0 {
        return Err(RemoteDesktopError::Protocol(
            "negative ASN.1 INTEGER not allowed for unsigned field".into(),
        ));
    }
    if val.len() == 5 {
        if val[0] != 0x00 {
            return Err(RemoteDesktopError::Protocol(
                "ASN.1 INTEGER exceeds 32 bits".into(),
            ));
        }
        return Ok(u32::from_be_bytes([val[1], val[2], val[3], val[4]]));
    }
    let mut be = [0u8; 4];
    be[4 - val.len()..].copy_from_slice(val);
    Ok(u32::from_be_bytes(be))
}

fn der_parse_u32_bits(val: &[u8]) -> Result<u32, RemoteDesktopError> {
    if val.is_empty() || val.len() > 5 {
        return Err(RemoteDesktopError::Protocol(
            "invalid ASN.1 INTEGER length".into(),
        ));
    }
    if val.len() == 5 {
        if val[0] != 0x00 {
            return Err(RemoteDesktopError::Protocol(
                "ASN.1 INTEGER exceeds 32 bits".into(),
            ));
        }
        return Ok(u32::from_be_bytes([val[1], val[2], val[3], val[4]]));
    }
    // Sign-extend negative two's complement 32-bit integers (e.g. Windows NTSTATUS 0xC000006D).
    let sign = if (val[0] & 0x80) != 0 { 0xFFu8 } else { 0x00u8 };
    let mut be = [sign; 4];
    be[4 - val.len()..].copy_from_slice(val);
    Ok(u32::from_be_bytes(be))
}

// ---------------------------------------------------------------------------
// X.509 Leaf Certificate SubjectPublicKey BIT STRING Value Extractor
// ---------------------------------------------------------------------------

/// Extract the raw `SubjectPublicKey` BIT STRING value octets from a DER-encoded X.509
/// certificate (per MS-CSSP §2.2.1.2).
///
/// Verifies that the BIT STRING's unused-bits prefix octet is `0x00` and returns the inner
/// public key octets (NOT the outer `SubjectPublicKeyInfo` SEQUENCE).
pub fn extract_subject_public_key(cert_der: &[u8]) -> Result<Vec<u8>, RemoteDesktopError> {
    if cert_der.len() > MAX_CREDSSP_PDU {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 certificate exceeds size limit".into(),
        ));
    }
    let mut pos = 0usize;
    let (cert_tag, cert_body) = der_read_tlv(cert_der, &mut pos, 0)?;
    if cert_tag != 0x30 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 certificate is not a DER SEQUENCE".into(),
        ));
    }

    // tbsCertificate (first field of Certificate)
    let mut cpos = 0usize;
    let (tbs_tag, tbs_body) = der_read_tlv(cert_body, &mut cpos, 1)?;
    if tbs_tag != 0x30 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 TBSCertificate is not a DER SEQUENCE".into(),
        ));
    }

    // Walk TBSCertificate:
    //   [0] version OPTIONAL
    //   serialNumber (INTEGER)
    //   signature (AlgorithmIdentifier SEQUENCE)
    //   issuer (Name SEQUENCE)
    //   validity (Validity SEQUENCE)
    //   subject (Name SEQUENCE)
    //   subjectPublicKeyInfo (SubjectPublicKeyInfo SEQUENCE)
    let mut tpos = 0usize;
    let (first_tag, _) = der_read_tlv(tbs_body, &mut tpos, 2)?;
    let fields_to_skip = if first_tag == 0xA0 {
        // Consumed optional [0] version; skip serialNumber, signature, issuer, validity, subject (5 fields).
        5usize
    } else if first_tag == 0x02 {
        // v1 certificate (no version field); already consumed serialNumber; skip 4 fields.
        4usize
    } else {
        return Err(RemoteDesktopError::TlsRejected(
            "unexpected first field in X.509 TBSCertificate".into(),
        ));
    };
    for _ in 0..fields_to_skip {
        let _ = der_read_tlv(tbs_body, &mut tpos, 2)?;
    }

    let (spki_tag, spki_body) = der_read_tlv(tbs_body, &mut tpos, 2)?;
    if spki_tag != 0x30 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 SubjectPublicKeyInfo is not a DER SEQUENCE".into(),
        ));
    }

    // SubjectPublicKeyInfo ::= SEQUENCE { algorithm AlgorithmIdentifier, subjectPublicKey BIT STRING }
    let mut spos = 0usize;
    let (alg_tag, _) = der_read_tlv(spki_body, &mut spos, 3)?;
    if alg_tag != 0x30 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 SubjectPublicKeyInfo algorithm is not a DER SEQUENCE".into(),
        ));
    }
    let (pk_tag, pk_body) = der_read_tlv(spki_body, &mut spos, 3)?;
    if pk_tag != 0x03 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 subjectPublicKey is not a BIT STRING".into(),
        ));
    }
    if pk_body.len() < 2 || pk_body[0] != 0x00 {
        return Err(RemoteDesktopError::TlsRejected(
            "X.509 subjectPublicKey BIT STRING has non-zero unused bits or empty key".into(),
        ));
    }
    Ok(pk_body[1..].to_vec())
}

// ---------------------------------------------------------------------------
// Minimal SPNEGO (MS-SPNG / RFC 4178) for NTLMSSP
// ---------------------------------------------------------------------------

/// Wrap an NTLM `NEGOTIATE_MESSAGE` inside GSS-API `InitialContextToken` + SPNEGO `NegTokenInit`.
pub fn encode_spnego_neg_token_init(ntlm_negotiate: &[u8]) -> Vec<u8> {
    let mech_types_seq = der_sequence(&[&der_oid(OID_NTLMSSP)]);
    let mech_types = der_ctx(0, &mech_types_seq);
    let mech_token = der_ctx(2, &der_octet_string(ntlm_negotiate));
    let neg_token_init = der_sequence(&[&mech_types, &mech_token]);
    let ctx0 = der_ctx(0, &neg_token_init);

    let spnego_oid = der_oid(OID_SPNEGO);
    let mut app_body = Vec::with_capacity(spnego_oid.len() + ctx0.len());
    app_body.extend_from_slice(&spnego_oid);
    app_body.extend_from_slice(&ctx0);
    der_tlv(0x60, &app_body)
}

/// Wrap an NTLM `AUTHENTICATE_MESSAGE` inside SPNEGO `NegTokenResp`.
pub fn encode_spnego_neg_token_resp(ntlm_authenticate: &[u8]) -> Vec<u8> {
    let resp_token = der_ctx(2, &der_octet_string(ntlm_authenticate));
    let neg_token_resp = der_sequence(&[&resp_token]);
    der_ctx(1, &neg_token_resp)
}

/// Unwrap either a SPNEGO `NegTokenResp` or raw `NTLMSSP\0` token from a server `negoToken`.
/// Returns `(raw_ntlm_bytes, was_spnego)`.
fn decode_server_nego_token(token: &[u8]) -> Result<(Vec<u8>, bool), RemoteDesktopError> {
    if token.starts_with(NTLMSSP_SIGNATURE) {
        return Ok((token.to_vec(), false));
    }
    let mut pos = 0usize;
    let (outer_tag, outer_body) = der_read_tlv(token, &mut pos, 0)?;
    if outer_tag != 0xA1 {
        return Err(RemoteDesktopError::Protocol(format!(
            "expected SPNEGO NegTokenResp (0xA1) or NTLMSSP token, got 0x{outer_tag:02x}"
        )));
    }
    let mut spos = 0usize;
    let (seq_tag, seq_body) = der_read_tlv(outer_body, &mut spos, 1)?;
    if seq_tag != 0x30 {
        return Err(RemoteDesktopError::Protocol(
            "SPNEGO NegTokenResp body is not a SEQUENCE".into(),
        ));
    }
    let mut fpos = 0usize;
    let mut response_token: Option<Vec<u8>> = None;
    while fpos < seq_body.len() {
        let (ftag, fbody) = der_read_tlv(seq_body, &mut fpos, 2)?;
        match ftag {
            0xA0 => {
                // negState: ENUMERATED (0=accept-completed, 1=accept-incomplete, 2=reject)
                let mut epos = 0usize;
                let (etag, ebody) = der_read_tlv(fbody, &mut epos, 3)?;
                if etag == 0x0A && ebody.len() == 1 && ebody[0] == 2 {
                    return Err(RemoteDesktopError::AuthFailed(
                        "Server rejected SPNEGO authentication".into(),
                    ));
                }
            }
            0xA2 => {
                // responseToken: OCTET STRING
                let mut rpos = 0usize;
                let (rtag, rbody) = der_read_tlv(fbody, &mut rpos, 3)?;
                if rtag != 0x04 {
                    return Err(RemoteDesktopError::Protocol(
                        "SPNEGO responseToken is not an OCTET STRING".into(),
                    ));
                }
                response_token = Some(rbody.to_vec());
            }
            _ => {}
        }
    }
    let inner = response_token.ok_or_else(|| {
        RemoteDesktopError::Protocol("SPNEGO NegTokenResp missing responseToken".into())
    })?;
    Ok((inner, true))
}

// ---------------------------------------------------------------------------
// CredSSP TSRequest / TSCredentials / TSPasswordCreds
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct TsRequest {
    version: u32,
    nego_token: Option<Vec<u8>>,
    auth_info: Option<Vec<u8>>,
    pub_key_auth: Option<Vec<u8>>,
    error_code: Option<u32>,
    client_nonce: Option<Vec<u8>>,
}

fn encode_ts_request(req: &TsRequest) -> Vec<u8> {
    let mut fields: Vec<Vec<u8>> = Vec::with_capacity(5);
    fields.push(der_ctx(0, &der_integer_u32(req.version)));

    if let Some(tok) = &req.nego_token {
        let item = der_sequence(&[&der_ctx(0, &der_octet_string(tok))]);
        let nego_data = der_sequence(&[&item]);
        fields.push(der_ctx(1, &nego_data));
    }
    if let Some(auth) = &req.auth_info {
        fields.push(der_ctx(2, &der_octet_string(auth)));
    }
    if let Some(pka) = &req.pub_key_auth {
        fields.push(der_ctx(3, &der_octet_string(pka)));
    }
    if let Some(err) = req.error_code {
        fields.push(der_ctx(4, &der_integer_u32(err)));
    }
    if let Some(nonce) = &req.client_nonce {
        fields.push(der_ctx(5, &der_octet_string(nonce)));
    }

    let refs: Vec<&[u8]> = fields.iter().map(Vec::as_slice).collect();
    der_sequence(&refs)
}

fn decode_ts_request(der: &[u8]) -> Result<TsRequest, RemoteDesktopError> {
    let mut pos = 0usize;
    let (tag, body) = der_read_tlv(der, &mut pos, 0)?;
    if tag != 0x30 {
        return Err(RemoteDesktopError::Protocol(format!(
            "expected CredSSP TSRequest SEQUENCE (0x30), got 0x{tag:02x}"
        )));
    }
    if pos != der.len() {
        return Err(RemoteDesktopError::Protocol(
            "trailing bytes after CredSSP TSRequest".into(),
        ));
    }
    let mut out = TsRequest::default();
    let mut fpos = 0usize;
    let mut saw_version = false;
    while fpos < body.len() {
        let (ftag, fbody) = der_read_tlv(body, &mut fpos, 1)?;
        match ftag {
            0xA0 => {
                let mut ipos = 0usize;
                let (itag, ibody) = der_read_tlv(fbody, &mut ipos, 2)?;
                if itag != 0x02 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.version is not an INTEGER".into(),
                    ));
                }
                out.version = der_parse_unsigned_u32(ibody)?;
                saw_version = true;
            }
            0xA1 => {
                // NegoData ::= SEQUENCE OF SEQUENCE { [0] OCTET STRING }
                let mut npos = 0usize;
                let (ntag, nbody) = der_read_tlv(fbody, &mut npos, 2)?;
                if ntag != 0x30 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.negoTokens is not a SEQUENCE".into(),
                    ));
                }
                let mut ipos = 0usize;
                if ipos < nbody.len() {
                    let (item_tag, item_body) = der_read_tlv(nbody, &mut ipos, 3)?;
                    if item_tag != 0x30 {
                        return Err(RemoteDesktopError::Protocol(
                            "NegoData item is not a SEQUENCE".into(),
                        ));
                    }
                    let mut cpos = 0usize;
                    let (ctag, cbody) = der_read_tlv(item_body, &mut cpos, 4)?;
                    if ctag != 0xA0 {
                        return Err(RemoteDesktopError::Protocol(
                            "NegoData item missing [0] negoToken".into(),
                        ));
                    }
                    let mut opos = 0usize;
                    let (otag, obody) = der_read_tlv(cbody, &mut opos, 5)?;
                    if otag != 0x04 {
                        return Err(RemoteDesktopError::Protocol(
                            "NegoData negoToken is not an OCTET STRING".into(),
                        ));
                    }
                    out.nego_token = Some(obody.to_vec());
                }
            }
            0xA2 => {
                let mut opos = 0usize;
                let (otag, obody) = der_read_tlv(fbody, &mut opos, 2)?;
                if otag != 0x04 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.authInfo is not an OCTET STRING".into(),
                    ));
                }
                out.auth_info = Some(obody.to_vec());
            }
            0xA3 => {
                let mut opos = 0usize;
                let (otag, obody) = der_read_tlv(fbody, &mut opos, 2)?;
                if otag != 0x04 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.pubKeyAuth is not an OCTET STRING".into(),
                    ));
                }
                out.pub_key_auth = Some(obody.to_vec());
            }
            0xA4 => {
                let mut ipos = 0usize;
                let (itag, ibody) = der_read_tlv(fbody, &mut ipos, 2)?;
                if itag != 0x02 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.errorCode is not an INTEGER".into(),
                    ));
                }
                out.error_code = Some(der_parse_u32_bits(ibody)?);
            }
            0xA5 => {
                let mut opos = 0usize;
                let (otag, obody) = der_read_tlv(fbody, &mut opos, 2)?;
                if otag != 0x04 {
                    return Err(RemoteDesktopError::Protocol(
                        "TSRequest.clientNonce is not an OCTET STRING".into(),
                    ));
                }
                out.client_nonce = Some(obody.to_vec());
            }
            _ => {}
        }
    }
    if !saw_version {
        return Err(RemoteDesktopError::Protocol(
            "TSRequest missing mandatory version field".into(),
        ));
    }
    Ok(out)
}

fn utf16le_no_nul(s: &str) -> Zeroizing<Vec<u8>> {
    let mut out = Zeroizing::new(Vec::with_capacity(s.len().saturating_mul(2)));
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// Encode `TSCredentials` containing `TSPasswordCreds` (UTF-16LE with NO NUL terminator)
/// inside a [`Zeroizing`] buffer.
pub fn encode_ts_credentials(domain: &str, user: &str, password: &str) -> Zeroizing<Vec<u8>> {
    let dom = utf16le_no_nul(domain);
    let usr = utf16le_no_nul(user);
    let pw = utf16le_no_nul(password);

    let f0 = der_tlv_zeroizing(0xA0, &der_tlv_zeroizing(0x04, &dom));
    let f1 = der_tlv_zeroizing(0xA1, &der_tlv_zeroizing(0x04, &usr));
    let f2 = der_tlv_zeroizing(0xA2, &der_tlv_zeroizing(0x04, &pw));

    let mut pw_creds_body = Zeroizing::new(Vec::with_capacity(f0.len() + f1.len() + f2.len()));
    pw_creds_body.extend_from_slice(&f0);
    pw_creds_body.extend_from_slice(&f1);
    pw_creds_body.extend_from_slice(&f2);
    let pw_creds_der = der_tlv_zeroizing(0x30, &pw_creds_body);

    let cred_type = der_ctx(0, &der_integer_u32(1)); // 1 = TSPasswordCreds
    let creds_octet = der_tlv_zeroizing(0x04, &pw_creds_der);
    let creds_ctx = der_tlv_zeroizing(0xA1, &creds_octet);

    let mut ts_creds_body = Zeroizing::new(Vec::with_capacity(cred_type.len() + creds_ctx.len()));
    ts_creds_body.extend_from_slice(&cred_type);
    ts_creds_body.extend_from_slice(&creds_ctx);
    der_tlv_zeroizing(0x30, &ts_creds_body)
}

fn compute_v6_binding_hash(magic: &[u8], client_nonce: &[u8], pub_key: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(magic);
    h.update(client_nonce);
    h.update(pub_key);
    h.finalize().into()
}

/// Read one DER-encoded `TSRequest` PDU directly from the TLS stream, strictly capped at
/// `MAX_CREDSSP_PDU` (64 KiB).
async fn read_ts_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<TsRequest, RemoteDesktopError> {
    let tag = reader
        .read_u8()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    if tag != 0x30 {
        return Err(RemoteDesktopError::Protocol(format!(
            "expected CredSSP TSRequest SEQUENCE (0x30), got 0x{tag:02x}"
        )));
    }
    let len_byte = reader
        .read_u8()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    let mut raw = Vec::new();
    raw.push(tag);
    raw.push(len_byte);

    let body_len = if (len_byte & 0x80) == 0 {
        usize::from(len_byte)
    } else {
        let count = usize::from(len_byte & 0x7F);
        if count == 0 || count > 2 {
            return Err(RemoteDesktopError::Protocol(
                "CredSSP TSRequest has invalid or oversized DER length".into(),
            ));
        }
        let mut lbuf = [0u8; 2];
        reader
            .read_exact(&mut lbuf[..count])
            .await
            .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
        raw.extend_from_slice(&lbuf[..count]);
        if lbuf[0] == 0 {
            return Err(RemoteDesktopError::Protocol(
                "non-canonical DER length in CredSSP TSRequest".into(),
            ));
        }
        let v = if count == 1 {
            usize::from(lbuf[0])
        } else {
            usize::from(u16::from_be_bytes(lbuf))
        };
        if v < 0x80 {
            return Err(RemoteDesktopError::Protocol(
                "non-minimal DER length in CredSSP TSRequest".into(),
            ));
        }
        v
    };

    let total_len = raw
        .len()
        .checked_add(body_len)
        .filter(|&n| n <= MAX_CREDSSP_PDU)
        .ok_or_else(|| {
            RemoteDesktopError::Protocol(format!(
                "CredSSP TSRequest exceeds {MAX_CREDSSP_PDU}-byte limit"
            ))
        })?;
    raw.resize(total_len, 0);
    let hdr_len = total_len - body_len;
    reader
        .read_exact(&mut raw[hdr_len..])
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;

    decode_ts_request(&raw)
}

async fn write_ts_request<W: AsyncWrite + Unpin>(
    writer: &mut W,
    req: &TsRequest,
) -> Result<(), RemoteDesktopError> {
    let encoded = encode_ts_request(req);
    writer
        .write_all(&encoded)
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    writer
        .flush()
        .await
        .map_err(|e| RemoteDesktopError::Io(e.to_string()))?;
    Ok(())
}

/// Run the full CredSSP v6 (or v2–v4 fallback) authentication exchange over an established TLS
/// stream.
///
/// All credentials and session keys are zeroized before this function returns (both on success
/// and on error).
pub async fn run_credssp<S>(
    stream: &mut S,
    leaf_cert_der: &[u8],
    subject_public_key: &[u8],
    domain: Option<&str>,
    username: &str,
    password: &Zeroizing<String>,
) -> Result<(), RemoteDesktopError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if subject_public_key.is_empty() {
        return Err(RemoteDesktopError::TlsRejected(
            "empty server public key for CredSSP".into(),
        ));
    }
    let (ntlm_domain, ntlm_user) = split_rdp_identity(domain, username);

    // 1. Client -> Server: TSRequest(v6, SPNEGO(NTLM NEGOTIATE))
    let negotiate_msg = encode_negotiate_message();
    let spnego_init = encode_spnego_neg_token_init(&negotiate_msg);
    write_ts_request(
        stream,
        &TsRequest {
            version: 6,
            nego_token: Some(spnego_init),
            ..Default::default()
        },
    )
    .await?;

    // 2. Server -> Client: TSRequest(server_version, SPNEGO/raw NTLM CHALLENGE)
    let srv_resp1 = read_ts_request(stream).await?;
    if let Some(code) = srv_resp1.error_code
        && code != 0
    {
        return Err(map_credssp_error_code(code));
    }
    let effective_version = srv_resp1.version.min(6);
    if effective_version < 2 {
        return Err(RemoteDesktopError::NegotiationFailed(format!(
            "unsupported CredSSP version {}",
            srv_resp1.version
        )));
    }
    let srv_nego1 = srv_resp1.nego_token.ok_or_else(|| {
        RemoteDesktopError::Protocol("CredSSP server response missing NTLM challenge".into())
    })?;
    let (challenge_raw, use_spnego) = decode_server_nego_token(&srv_nego1)?;

    // 3. Build NTLM AUTHENTICATE (with MIC + EPA channel bindings) + persistent NtlmSession
    let (auth_msg, mut ntlm_session): (Vec<u8>, NtlmSession) = build_authenticate_message(
        &negotiate_msg,
        &challenge_raw,
        &ntlm_domain,
        &ntlm_user,
        password.as_str(),
        Some(leaf_cert_der),
    )?;
    let auth_nego_token = if use_spnego {
        encode_spnego_neg_token_resp(&auth_msg)
    } else {
        auth_msg
    };

    // 4. Compute client pubKeyAuth (seq 0 on client_seal_rc4)
    let (client_nonce, sealed_pub_key_auth) = if effective_version >= 5 {
        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce)
            .map_err(|e| RemoteDesktopError::Io(format!("CSPRNG failure: {e}")))?;
        let client_hash =
            compute_v6_binding_hash(CLIENT_TO_SERVER_MAGIC, &nonce, subject_public_key);
        let sealed = ntlm_session.seal(&client_hash);
        (Some(nonce), sealed)
    } else {
        let sealed = ntlm_session.seal(subject_public_key);
        (None, sealed)
    };

    // 5. Client -> Server: TSRequest(version, negoTokens=[AUTHENTICATE], pubKeyAuth, clientNonce)
    write_ts_request(
        stream,
        &TsRequest {
            version: effective_version,
            nego_token: Some(auth_nego_token),
            pub_key_auth: Some(sealed_pub_key_auth),
            client_nonce: client_nonce.map(|n| n.to_vec()),
            ..Default::default()
        },
    )
    .await?;

    // 6. Server -> Client: TSRequest(version, pubKeyAuth) — verify BEFORE ever sending authInfo!
    let srv_resp2 = read_ts_request(stream).await?;
    if let Some(code) = srv_resp2.error_code
        && code != 0
    {
        return Err(map_credssp_error_code(code));
    }
    let srv_pka = srv_resp2.pub_key_auth.ok_or_else(|| {
        RemoteDesktopError::AuthFailed(
            "CredSSP server did not return pubKeyAuth verification token".into(),
        )
    })?;
    let decrypted_pka = ntlm_session.unseal(&srv_pka)?;

    let pka_valid = if let Some(nonce) = &client_nonce {
        let expected = compute_v6_binding_hash(SERVER_TO_CLIENT_MAGIC, nonce, subject_public_key);
        ct_eq(&decrypted_pka, &expected)
    } else {
        let mut expected = subject_public_key.to_vec();
        expected[0] = expected[0].wrapping_add(1);
        ct_eq(&decrypted_pka, &expected)
    };

    if !pka_valid {
        return Err(RemoteDesktopError::AuthFailed(
            "CredSSP server public key binding verification failed".into(),
        ));
    }

    // 7. Client -> Server: TSRequest(version, authInfo = NTLM_Seal(TSCredentials)) at seq 1
    //    (continuing the SAME persistent client_seal_rc4 stream from pubKeyAuth!).
    let ts_creds = encode_ts_credentials(&ntlm_domain, &ntlm_user, password.as_str());
    let sealed_auth_info = ntlm_session.seal(&ts_creds);
    drop(ts_creds);

    write_ts_request(
        stream,
        &TsRequest {
            version: effective_version,
            auth_info: Some(sealed_auth_info),
            ..Default::default()
        },
    )
    .await?;

    // `ntlm_session` drops here and zeroizes all directional keys & RC4 states.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_desktop::rdp::ntlm::{
        CLIENT_NEGOTIATE_FLAGS, NTLMSSP_NEGOTIATE_KEY_EXCH, Rc4, compute_channel_bindings_hash,
        hmac_md5, ntowfv2,
    };

    #[test]
    fn identity_splitting_rules() {
        assert_eq!(
            split_rdp_identity(Some("CORP"), "alice"),
            ("CORP".into(), "alice".into())
        );
        assert_eq!(
            split_rdp_identity(Some("CORP"), r"OTHER\alice"),
            ("CORP".into(), r"OTHER\alice".into())
        );
        assert_eq!(
            split_rdp_identity(None, r"CORP\alice"),
            ("CORP".into(), "alice".into())
        );
        assert_eq!(
            split_rdp_identity(Some(""), r".\localadmin"),
            ("".into(), "localadmin".into())
        );
        assert_eq!(
            split_rdp_identity(None, "alice@corp.local"),
            ("".into(), "alice@corp.local".into())
        );
        assert_eq!(
            split_rdp_identity(None, "alice"),
            ("".into(), "alice".into())
        );
    }

    #[test]
    fn ntstatus_error_code_mapping_and_signed_der_decoding() {
        assert!(matches!(
            map_credssp_error_code(STATUS_LOGON_FAILURE),
            RemoteDesktopError::AuthFailed(m) if m.contains("Invalid username or password")
        ));
        assert!(matches!(
            map_credssp_error_code(STATUS_WRONG_PASSWORD),
            RemoteDesktopError::AuthFailed(m) if m.contains("Incorrect password")
        ));
        assert!(matches!(
            map_credssp_error_code(STATUS_ACCOUNT_DISABLED),
            RemoteDesktopError::AuthFailed(m) if m.contains("disabled")
        ));
        assert!(matches!(
            map_credssp_error_code(STATUS_ACCOUNT_LOCKED_OUT),
            RemoteDesktopError::AuthFailed(m) if m.contains("locked")
        ));
        assert!(matches!(
            map_credssp_error_code(STATUS_PASSWORD_EXPIRED),
            RemoteDesktopError::AuthFailed(m) if m.contains("expired")
        ));
        assert!(matches!(
            map_credssp_error_code(STATUS_NO_LOGON_SERVERS),
            RemoteDesktopError::AuthFailed(m) if m.contains("logon servers")
        ));
        assert!(matches!(
            map_credssp_error_code(SEC_E_UNSUPPORTED_FUNCTION),
            RemoteDesktopError::NegotiationFailed(_)
        ));

        // Windows encodes 0xC000006D as 4-byte negative two's complement; other stacks may use 5-byte positive.
        assert_eq!(
            der_parse_u32_bits(&[0xC0, 0x00, 0x00, 0x6D]).unwrap(),
            STATUS_LOGON_FAILURE
        );
        assert_eq!(
            der_parse_u32_bits(&[0x00, 0xC0, 0x00, 0x00, 0x6D]).unwrap(),
            STATUS_LOGON_FAILURE
        );

        // TSRequest.version MUST reject negative ASN.1 INTEGER values (e.g. -1 = 0xFF).
        let neg_ver = der_sequence(&[&der_ctx(0, &der_tlv(0x02, &[0xFF]))]);
        assert!(decode_ts_request(&neg_ver).is_err());
        let neg_ver2 = der_sequence(&[&der_ctx(0, &der_tlv(0x02, &[0x80, 0x00]))]);
        assert!(decode_ts_request(&neg_ver2).is_err());
    }

    fn build_synthetic_x509(v3: bool, unused_bits: u8, raw_key: &[u8]) -> Vec<u8> {
        let mut bit_string = Vec::with_capacity(1 + raw_key.len());
        bit_string.push(unused_bits);
        bit_string.extend_from_slice(raw_key);
        let spki = der_sequence(&[
            &der_sequence(&[&der_oid(&[0x2a, 0x86])]),
            &der_tlv(0x03, &bit_string),
        ]);
        let mut tbs_fields: Vec<Vec<u8>> = Vec::new();
        if v3 {
            tbs_fields.push(der_ctx(0, &der_integer_u32(2))); // v3
        }
        tbs_fields.push(der_integer_u32(1)); // serial
        tbs_fields.push(der_sequence(&[])); // sigAlg
        tbs_fields.push(der_sequence(&[])); // issuer
        tbs_fields.push(der_sequence(&[])); // validity
        tbs_fields.push(der_sequence(&[])); // subject
        tbs_fields.push(spki);
        let refs: Vec<&[u8]> = tbs_fields.iter().map(Vec::as_slice).collect();
        let tbs = der_sequence(&refs);
        der_sequence(&[&tbs, &der_sequence(&[]), &der_tlv(0x03, &[0x00, 0xAA])])
    }

    #[test]
    fn x509_subject_public_key_extraction_and_validation() {
        let key_octets = [
            0x30, 0x09, 0x02, 0x04, 0xDE, 0xAD, 0xBE, 0xEF, 0x02, 0x01, 0x03,
        ];
        let v3_cert = build_synthetic_x509(true, 0x00, &key_octets);
        assert_eq!(extract_subject_public_key(&v3_cert).unwrap(), key_octets);

        let v1_cert = build_synthetic_x509(false, 0x00, &key_octets);
        assert_eq!(extract_subject_public_key(&v1_cert).unwrap(), key_octets);

        let bad_unused = build_synthetic_x509(true, 0x03, &key_octets);
        assert!(extract_subject_public_key(&bad_unused).is_err());
    }

    /// Minimal mock CredSSP server that verifies NTLM MIC, EPA channel bindings, pubKeyAuth,
    /// and decrypts TSCredentials using the persistent RC4 keystream.
    #[allow(clippy::too_many_arguments)]
    async fn run_mock_credssp_server<S>(
        stream: &mut S,
        server_version: u32,
        leaf_cert_der: &[u8],
        pub_key: &[u8],
        expected_domain: &str,
        expected_user: &str,
        expected_password: &str,
        tamper_pub_key_auth: bool,
        inject_error: Option<u32>,
    ) -> Result<Option<(String, String, String)>, String>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        // 1. Read TSRequest with SPNEGO(NEGOTIATE)
        let req1 = read_ts_request(stream).await.map_err(|e| e.to_string())?;
        let spnego1 = req1.nego_token.ok_or("missing negoToken 1")?;
        // Extract NTLM NEGOTIATE inside SPNEGO
        let neg_pos = spnego1
            .windows(8)
            .position(|w| w == NTLMSSP_SIGNATURE)
            .ok_or("missing NTLMSSP in NegTokenInit")?;
        let neg_msg = spnego1[neg_pos..].to_vec();

        // 2. Build NTLM CHALLENGE
        let server_challenge = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let mut target_info = Vec::new();
        target_info.extend_from_slice(&0x0007u16.to_le_bytes()); // MsvAvTimestamp
        target_info.extend_from_slice(&8u16.to_le_bytes());
        target_info.extend_from_slice(&0x01DB_1234_5678_9ABCu64.to_le_bytes());
        target_info.extend_from_slice(&[0, 0, 0, 0]);

        let mut chal = Vec::new();
        chal.extend_from_slice(NTLMSSP_SIGNATURE);
        chal.extend_from_slice(&2u32.to_le_bytes());
        chal.extend_from_slice(&[0, 0, 0, 0, 56, 0, 0, 0]); // TargetName empty
        chal.extend_from_slice(&CLIENT_NEGOTIATE_FLAGS.to_le_bytes());
        chal.extend_from_slice(&server_challenge);
        chal.extend_from_slice(&[0u8; 8]);
        let ti_len = target_info.len() as u16;
        chal.extend_from_slice(&ti_len.to_le_bytes());
        chal.extend_from_slice(&ti_len.to_le_bytes());
        chal.extend_from_slice(&56u32.to_le_bytes());
        chal.extend_from_slice(&[10, 0, 0, 0, 0, 0, 0, 15]);
        chal.extend_from_slice(&target_info);

        // Wrap challenge in SPNEGO NegTokenResp
        let neg_state = der_ctx(0, &der_tlv(0x0A, &[1])); // accept-incomplete
        let supp_mech = der_ctx(1, &der_oid(OID_NTLMSSP));
        let resp_tok = der_ctx(2, &der_octet_string(&chal));
        let spnego_chal = der_ctx(1, &der_sequence(&[&neg_state, &supp_mech, &resp_tok]));

        write_ts_request(
            stream,
            &TsRequest {
                version: server_version,
                nego_token: Some(spnego_chal),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        // 3. Read TSRequest with AUTHENTICATE + pubKeyAuth (+ clientNonce for v5/v6)
        let req2 = read_ts_request(stream).await.map_err(|e| e.to_string())?;
        if let Some(code) = inject_error {
            write_ts_request(
                stream,
                &TsRequest {
                    version: server_version,
                    error_code: Some(code),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())?;
            return Ok(None);
        }

        let spnego2 = req2.nego_token.ok_or("missing negoToken 2")?;
        let (auth_msg, _) = decode_server_nego_token(&spnego2).map_err(|e| e.to_string())?;

        // Parse NT response & EncryptedRandomSessionKey from AUTHENTICATE_MESSAGE
        let read_buf = |off: usize| -> &[u8] {
            let len = usize::from(u16::from_le_bytes([auth_msg[off], auth_msg[off + 1]]));
            let pos = u32::from_le_bytes([
                auth_msg[off + 4],
                auth_msg[off + 5],
                auth_msg[off + 6],
                auth_msg[off + 7],
            ]) as usize;
            &auth_msg[pos..pos + len]
        };
        let nt_resp = read_buf(20);
        let enc_key = read_buf(52);
        let flags = u32::from_le_bytes([auth_msg[60], auth_msg[61], auth_msg[62], auth_msg[63]]);

        // Verify EPA channel bindings hash is inside nt_resp
        let expected_cb = compute_channel_bindings_hash(leaf_cert_der);
        if !nt_resp.windows(16).any(|w| w == expected_cb) {
            return Err("missing EPA channel bindings".into());
        }

        // Derive SessionBaseKey & ExportedSessionKey
        let key_nt = ntowfv2(expected_password, expected_user, expected_domain);
        let nt_proof = &nt_resp[0..16];
        let mut proof_in = Vec::with_capacity(8 + nt_resp.len() - 16);
        proof_in.extend_from_slice(&server_challenge);
        proof_in.extend_from_slice(&nt_resp[16..]);
        if hmac_md5(&*key_nt, &proof_in) != nt_proof {
            return Err("NTProofStr mismatch".into());
        }
        let session_base_key = hmac_md5(&*key_nt, nt_proof);
        let key_exch = (flags & NTLMSSP_NEGOTIATE_KEY_EXCH) != 0;
        let mut exported_key = [0u8; 16];
        if key_exch {
            let mut rc4 = Rc4::new(&session_base_key);
            let dec = rc4.process(enc_key);
            exported_key.copy_from_slice(&dec);
        } else {
            exported_key = session_base_key;
        }

        // Verify MIC
        let mut auth_zero = auth_msg.clone();
        auth_zero[72..88].fill(0);
        let mut mic_in = Vec::new();
        mic_in.extend_from_slice(&neg_msg);
        mic_in.extend_from_slice(&chal);
        mic_in.extend_from_slice(&auth_zero);
        if hmac_md5(&exported_key, &mic_in) != auth_msg[72..88] {
            return Err("MIC mismatch".into());
        }

        let mut srv_ntlm = NtlmSession::from_exported_session_key(&exported_key, key_exch);

        // Verify client pubKeyAuth
        let cli_pka_raw = req2.pub_key_auth.ok_or("missing client pubKeyAuth")?;
        let cli_pka = srv_ntlm
            .unseal_as_server(&cli_pka_raw)
            .map_err(|e| e.to_string())?;
        let effective = server_version.min(6);
        let srv_pka_plain = if effective >= 5 {
            let nonce = req2.client_nonce.ok_or("missing clientNonce for v6")?;
            let expected_cli = compute_v6_binding_hash(CLIENT_TO_SERVER_MAGIC, &nonce, pub_key);
            if !ct_eq(&cli_pka, &expected_cli) {
                return Err("client v6 pubKeyAuth mismatch".into());
            }
            let mut h = compute_v6_binding_hash(SERVER_TO_CLIENT_MAGIC, &nonce, pub_key).to_vec();
            if tamper_pub_key_auth {
                h[0] ^= 0xFF;
            }
            h
        } else {
            if !ct_eq(&cli_pka, pub_key) {
                return Err("client v2 pubKeyAuth mismatch".into());
            }
            let mut resp = pub_key.to_vec();
            resp[0] = resp[0].wrapping_add(if tamper_pub_key_auth { 2 } else { 1 });
            resp
        };

        let srv_pka_sealed = srv_ntlm.seal_as_server(&srv_pka_plain);
        write_ts_request(
            stream,
            &TsRequest {
                version: effective,
                pub_key_auth: Some(srv_pka_sealed),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| e.to_string())?;

        // 4. Read authInfo (must NOT arrive if tamper_pub_key_auth was true!)
        let req3 = match read_ts_request(stream).await {
            Ok(r) => r,
            Err(_) if tamper_pub_key_auth => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        if tamper_pub_key_auth {
            return Err("client sent authInfo despite tampered pubKeyAuth!".into());
        }
        let sealed_auth = req3.auth_info.ok_or("missing authInfo")?;
        let dec_creds = srv_ntlm
            .unseal_as_server(&sealed_auth)
            .map_err(|e| e.to_string())?;

        // Parse TSCredentials -> TSPasswordCreds
        let mut p = 0usize;
        let (_, creds_seq) = der_read_tlv(&dec_creds, &mut p, 0).map_err(|e| e.to_string())?;
        let mut cp = 0usize;
        let _ = der_read_tlv(creds_seq, &mut cp, 1).map_err(|e| e.to_string())?; // credType
        let (_, c1) = der_read_tlv(creds_seq, &mut cp, 1).map_err(|e| e.to_string())?;
        let mut c1p = 0usize;
        let (_, pw_der) = der_read_tlv(c1, &mut c1p, 2).map_err(|e| e.to_string())?;
        let mut pp = 0usize;
        let (_, pw_seq) = der_read_tlv(pw_der, &mut pp, 0).map_err(|e| e.to_string())?;
        let mut fp = 0usize;
        let mut fields = Vec::new();
        for _ in 0..3 {
            let (_, ctx_body) = der_read_tlv(pw_seq, &mut fp, 1).map_err(|e| e.to_string())?;
            let mut op = 0usize;
            let (_, oct) = der_read_tlv(ctx_body, &mut op, 2).map_err(|e| e.to_string())?;
            let u16s: Vec<u16> = oct
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let s = String::from_utf16(&u16s).map_err(|e| e.to_string())?;
            // Verify NO NUL terminator!
            if s.contains('\0') {
                return Err("TSPasswordCreds field unexpectedly contains NUL".into());
            }
            fields.push(s);
        }
        Ok(Some((
            fields[0].clone(),
            fields[1].clone(),
            fields[2].clone(),
        )))
    }

    #[tokio::test]
    async fn credssp_v6_and_v2_roundtrip_and_mitm_rejection() {
        let pub_key = vec![
            0x30, 0x09, 0x02, 0x04, 0x12, 0x34, 0x56, 0x78, 0x02, 0x01, 0x03,
        ];
        let leaf_cert = build_synthetic_x509(true, 0x00, &pub_key);
        let extracted_pk = extract_subject_public_key(&leaf_cert).unwrap();
        assert_eq!(extracted_pk, pub_key);

        // 1. CredSSP v6 full round-trip
        for ver in [6u32, 2u32] {
            let (mut srv_s, mut cli_s) = tokio::io::duplex(32 * 1024);
            let cert_c = leaf_cert.clone();
            let pk_c = pub_key.clone();
            let srv = tokio::spawn(async move {
                run_mock_credssp_server(
                    &mut srv_s,
                    ver,
                    &cert_c,
                    &pk_c,
                    "CORP",
                    "alice",
                    "S3cr3t!Pass",
                    false,
                    None,
                )
                .await
            });
            let pw = Zeroizing::new("S3cr3t!Pass".to_string());
            run_credssp(&mut cli_s, &leaf_cert, &pub_key, None, r"CORP\alice", &pw)
                .await
                .unwrap();
            let creds = srv.await.unwrap().unwrap().unwrap();
            assert_eq!(creds, ("CORP".into(), "alice".into(), "S3cr3t!Pass".into()));
        }

        // 2. Tampered pubKeyAuth MUST abort BEFORE sending authInfo
        {
            let (mut srv_s, mut cli_s) = tokio::io::duplex(32 * 1024);
            let cert_c = leaf_cert.clone();
            let pk_c = pub_key.clone();
            let srv = tokio::spawn(async move {
                run_mock_credssp_server(
                    &mut srv_s,
                    6,
                    &cert_c,
                    &pk_c,
                    "",
                    "bob",
                    "TopSecret",
                    true,
                    None,
                )
                .await
            });
            let pw = Zeroizing::new("TopSecret".to_string());
            let err = run_credssp(&mut cli_s, &leaf_cert, &pub_key, None, "bob", &pw)
                .await
                .unwrap_err();
            drop(cli_s);
            assert!(matches!(err, RemoteDesktopError::AuthFailed(_)), "{err:?}");
            // Server asserts that NO authInfo was received.
            assert_eq!(srv.await.unwrap().unwrap(), None);
        }

        // 3. Server NTSTATUS errorCode (account locked out)
        {
            let (mut srv_s, mut cli_s) = tokio::io::duplex(32 * 1024);
            let cert_c = leaf_cert.clone();
            let pk_c = pub_key.clone();
            let srv = tokio::spawn(async move {
                run_mock_credssp_server(
                    &mut srv_s,
                    6,
                    &cert_c,
                    &pk_c,
                    "",
                    "bob",
                    "wrong",
                    false,
                    Some(STATUS_ACCOUNT_LOCKED_OUT),
                )
                .await
            });
            let pw = Zeroizing::new("wrong".to_string());
            let err = run_credssp(&mut cli_s, &leaf_cert, &pub_key, None, "bob", &pw)
                .await
                .unwrap_err();
            assert!(matches!(err, RemoteDesktopError::AuthFailed(m) if m.contains("locked")));
            let _ = srv.await;
        }
    }
}
