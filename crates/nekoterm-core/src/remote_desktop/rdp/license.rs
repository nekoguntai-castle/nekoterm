//! Client side of RDP licensing (MS-RDPELE), enough to get a server that insists on a license
//! exchange (xrdp 0.9 does) to go on to Demand Active.
//!
//! The server sends a LICENSE_REQUEST (server random, product info, its certificate). The client
//! answers with a NEW_LICENSE_REQUEST (client random, a premaster secret encrypted with the
//! certificate's RSA key, user and machine name). The server then either ends licensing with an
//! error alert whose code is STATUS_VALID_CLIENT (xrdp and Windows servers without a license
//! server do this), or sends a PLATFORM_CHALLENGE that the client answers with a
//! PLATFORM_CHALLENGE_RESPONSE, and finishes with NEW_LICENSE, UPGRADE_LICENSE or the same alert.
//! NekoTerm does not keep a license: it never asks for a stored one and never sends a LICENSE_INFO.
//!
//! The state machine is pure (bytes in, bytes out) so it can be tested and fuzzed without a socket.
//! Every server byte is read through a bounds-checked cursor. Message layouts and key derivation
//! follow MS-RDPELE and MS-RDPBCGR (proprietary server certificate, 2.2.1.4.3.1.1).

use super::credssp::{der_read_tlv, extract_subject_public_key};
use super::ntlm::{Rc4, md5};
use crate::remote_desktop::RemoteDesktopError;
use num_bigint::BigUint;
use sha1::{Digest, Sha1};
use zeroize::Zeroizing;

/// What the user sees when a server asks for licensing that cannot be completed.
pub const LICENSING_UNSUPPORTED: &str =
    "This server asks for RDP licensing that NekoTerm cannot complete";

/// `SEC_LICENSE_PKT` in the security header's flags.
pub(super) const SEC_LICENSE_PKT: u16 = 0x0080;

const LICENSE_REQUEST: u8 = 0x01;
const PLATFORM_CHALLENGE: u8 = 0x02;
const NEW_LICENSE: u8 = 0x03;
const UPGRADE_LICENSE: u8 = 0x04;
const LICENSE_INFO: u8 = 0x12;
const NEW_LICENSE_REQUEST: u8 = 0x13;
const PLATFORM_CHALLENGE_RESPONSE: u8 = 0x15;
const ERROR_ALERT: u8 = 0xFF;

const PREAMBLE_VERSION_3_0: u8 = 0x03;
const EXTENDED_ERROR_MSG_SUPPORTED: u8 = 0x80;

const BB_DATA_BLOB: u16 = 0x0001;
const BB_RANDOM_BLOB: u16 = 0x0002;
const BB_CERTIFICATE_BLOB: u16 = 0x0003;
const BB_ENCRYPTED_DATA_BLOB: u16 = 0x0009;
const BB_CLIENT_USER_NAME_BLOB: u16 = 0x000F;
const BB_CLIENT_MACHINE_NAME_BLOB: u16 = 0x0010;

const KEY_EXCHANGE_ALG_RSA: u32 = 1;
/// CLIENT_OS_ID_WINNT_POST_52 | CLIENT_IMAGE_ID_MICROSOFT.
const PLATFORM_ID: u32 = 0x0401_0000;
const STATUS_VALID_CLIENT: u32 = 0x0000_0007;
const ST_TOTAL_ABORT: u32 = 1;
const ST_NO_TRANSITION: u32 = 2;
const ST_RESET_PHASE_TO_START: u32 = 3;
const ST_RESEND_LAST_MESSAGE: u32 = 4;

const PLATFORM_CHALLENGE_RESPONSE_VERSION: u16 = 0x0100;
const OTHER_PLATFORM_CHALLENGE_TYPE: u16 = 0xFF00;
const LICENSE_DETAIL_DETAIL: u16 = 0x0003;

const PREMASTER_LEN: usize = 48;
const RANDOM_LEN: usize = 32;
/// Longest user or machine name sent (bytes, without the terminating zero).
const MAX_NAME_LEN: usize = 63;
/// Largest RSA modulus and smallest key that can carry the 48-byte premaster secret.
const MAX_MODULUS_BITS: u64 = 8192;
const MAX_EXPONENT_BITS: u64 = 64;
/// Most certificates read from an X.509 chain in the server certificate blob.
const MAX_CHAIN_CERTS: u32 = 16;

fn unsupported() -> RemoteDesktopError {
    RemoteDesktopError::NegotiationFailed(LICENSING_UNSUPPORTED.into())
}

/// Bounds-checked reader over server bytes.
struct Cursor<'a> {
    data: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.data.len() {
            return None;
        }
        let (head, rest) = self.data.split_at(n);
        self.data = rest;
        Some(head)
    }
    fn u16(&mut self) -> Option<u16> {
        let b = self.bytes(2)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        let b = self.bytes(4)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    /// A LICENSE_BINARY_BLOB: type, length, data.
    fn blob(&mut self) -> Option<(u16, &'a [u8])> {
        let ty = self.u16()?;
        let len = usize::from(self.u16()?);
        Some((ty, self.bytes(len)?))
    }
}

/// Whether the body (what follows the MCS header) is a licensing PDU: the license flag is set in
/// the security header and the preamble is valid (a known message type, version 2 or 3, a size that
/// fits the body). The caller tries Demand Active first, because its total length field can also
/// have the flag's bit set; anything that is neither is not licensing.
pub fn is_license_pdu(body: &[u8]) -> bool {
    split_pdu(body).is_some()
}

/// Split a licensing PDU into message type and payload (after security header and preamble).
/// The security header's high flags are not checked: xrdp puts the message length there. The
/// preamble version is 3 for RDP 5 and later and 2 for the RDP 4 style that xrdp 0.9 sends.
fn split_pdu(body: &[u8]) -> Option<(u8, &[u8])> {
    if body.len() < 8 || u16::from_le_bytes([body[0], body[1]]) & SEC_LICENSE_PKT == 0 {
        return None;
    }
    let msg_type = body[4];
    if !matches!(
        msg_type,
        LICENSE_REQUEST
            | PLATFORM_CHALLENGE
            | NEW_LICENSE
            | UPGRADE_LICENSE
            | LICENSE_INFO
            | NEW_LICENSE_REQUEST
            | PLATFORM_CHALLENGE_RESPONSE
            | ERROR_ALERT
    ) || !matches!(body[5] & 0x0F, 2 | 3)
    {
        return None;
    }
    let size = usize::from(u16::from_le_bytes([body[6], body[7]]));
    if size < 4 || 4 + size > body.len() {
        return None;
    }
    Some((msg_type, &body[8..4 + size]))
}

fn build_pdu(msg_type: u8, payload: &[u8]) -> Result<Vec<u8>, RemoteDesktopError> {
    let size = u16::try_from(payload.len() + 4).map_err(|_| unsupported())?;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&SEC_LICENSE_PKT.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.push(msg_type);
    out.push(PREAMBLE_VERSION_3_0 | EXTENDED_ERROR_MSG_SUPPORTED);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn push_blob(out: &mut Vec<u8>, ty: u16, data: &[u8]) -> Result<(), RemoteDesktopError> {
    let len = u16::try_from(data.len()).map_err(|_| unsupported())?;
    out.extend_from_slice(&ty.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// The server's RSA public key, from the certificate in the LICENSE_REQUEST.
struct ServerKey {
    n: BigUint,
    e: BigUint,
    /// Bytes the encrypted premaster secret takes (before the 8 zero bytes of padding).
    mod_len: usize,
}

impl ServerKey {
    fn new(n: BigUint, e: BigUint, mod_len: usize) -> Option<Self> {
        let ok = n.bits() <= MAX_MODULUS_BITS
            && n.bits() > (PREMASTER_LEN as u64) * 8
            && e.bits() <= MAX_EXPONENT_BITS
            && e.bits() > 1
            && mod_len > PREMASTER_LEN
            && mod_len <= (MAX_MODULUS_BITS / 8) as usize
            && n.bits().div_ceil(8) as usize <= mod_len;
        ok.then_some(Self { n, e, mod_len })
    }

    /// Raw RSA with little-endian input and output, as the licensing protocol wants it.
    fn encrypt(&self, premaster: &[u8; PREMASTER_LEN]) -> Option<Vec<u8>> {
        let m = BigUint::from_bytes_le(premaster);
        if m >= self.n {
            return None;
        }
        let mut out = m.modpow(&self.e, &self.n).to_bytes_le();
        out.resize(self.mod_len, 0);
        Some(out)
    }
}

/// Proprietary certificate (MS-RDPBCGR 2.2.1.4.3.1.1) or X.509 chain (2.2.1.4.3.1.2).
fn parse_server_certificate(blob: &[u8]) -> Option<ServerKey> {
    let mut c = Cursor::new(blob);
    let version = c.u32()?;
    match version & 0x7FFF_FFFF {
        1 => parse_proprietary(&mut c),
        2 => parse_x509_chain(&mut c),
        _ => None,
    }
}

fn parse_proprietary(c: &mut Cursor<'_>) -> Option<ServerKey> {
    let _sig_alg = c.u32()?;
    let _key_alg = c.u32()?;
    let blob_type = c.u16()?;
    let blob_len = usize::from(c.u16()?);
    if blob_type != 0x0006 {
        return None;
    }
    let mut k = Cursor::new(c.bytes(blob_len)?);
    if k.u32()? != 0x3141_5352 {
        return None; // "RSA1"
    }
    let key_len = k.u32()? as usize;
    let _bit_len = k.u32()?;
    let _data_len = k.u32()?;
    let exp = k.u32()?;
    // The modulus is followed by 8 bytes of zero padding that are part of key_len.
    if !(8 + PREMASTER_LEN + 1..=8 + (MAX_MODULUS_BITS / 8) as usize).contains(&key_len) {
        return None;
    }
    let modulus = k.bytes(key_len - 8)?;
    ServerKey::new(
        BigUint::from_bytes_le(modulus),
        BigUint::from(exp),
        key_len - 8,
    )
}

fn parse_x509_chain(c: &mut Cursor<'_>) -> Option<ServerKey> {
    let count = c.u32()?;
    if count == 0 || count > MAX_CHAIN_CERTS {
        return None;
    }
    let mut certs = Vec::new();
    for _ in 0..count {
        let len = c.u32()? as usize;
        certs.push(c.bytes(len)?);
    }
    // The key is in the last certificate of the chain (the Terminal Server certificate), as FreeRDP
    // reads it. If that is not an RSA key, try the one before it, then the rest.
    let n = certs.len();
    let order: Vec<usize> = (0..n).rev().collect();
    order.into_iter().find_map(|i| rsa_key_from_x509(certs[i]))
}

fn rsa_key_from_x509(cert: &[u8]) -> Option<ServerKey> {
    let spk = extract_subject_public_key(cert).ok()?;
    let mut pos = 0usize;
    let (tag, seq) = der_read_tlv(&spk, &mut pos, 0).ok()?;
    if tag != 0x30 {
        return None;
    }
    let mut p = 0usize;
    let (t1, n) = der_read_tlv(seq, &mut p, 1).ok()?;
    let (t2, e) = der_read_tlv(seq, &mut p, 1).ok()?;
    if t1 != 0x02 || t2 != 0x02 {
        return None;
    }
    let n = BigUint::from_bytes_be(n);
    let mod_len = n.bits().div_ceil(8) as usize;
    ServerKey::new(n, BigUint::from_bytes_be(e), mod_len)
}

/// MD5(Salt + SHA1(Input + Salt + Salt1 + Salt2)), the "SaltedHash" of MS-RDPELE 5.1.3.
fn salted_hash(
    salt: &[u8; 48],
    input: &[u8],
    salt1: &[u8; RANDOM_LEN],
    salt2: &[u8; RANDOM_LEN],
) -> [u8; 16] {
    let mut sha = Sha1::new();
    sha.update(input);
    sha.update(salt);
    sha.update(salt1);
    sha.update(salt2);
    let digest = sha.finalize();
    let mut buf = Zeroizing::new(Vec::with_capacity(48 + 20));
    buf.extend_from_slice(salt);
    buf.extend_from_slice(&digest);
    md5(&buf)
}

/// The three-part hash `Hash("A") + Hash("BB") + Hash("CCC")`.
fn triple_hash(
    salt: &[u8; 48],
    salt1: &[u8; RANDOM_LEN],
    salt2: &[u8; RANDOM_LEN],
) -> Zeroizing<[u8; 48]> {
    let mut out = Zeroizing::new([0u8; 48]);
    out[0..16].copy_from_slice(&salted_hash(salt, b"A", salt1, salt2));
    out[16..32].copy_from_slice(&salted_hash(salt, b"BB", salt1, salt2));
    out[32..48].copy_from_slice(&salted_hash(salt, b"CCC", salt1, salt2));
    out
}

/// Keys of one licensing exchange.
pub(super) struct LicenseKeys {
    mac_salt: Zeroizing<[u8; 16]>,
    encryption: Zeroizing<[u8; 16]>,
}

impl LicenseKeys {
    pub(super) fn derive(
        premaster: &[u8; PREMASTER_LEN],
        client_random: &[u8; RANDOM_LEN],
        server_random: &[u8; RANDOM_LEN],
    ) -> Self {
        let master = triple_hash(premaster, client_random, server_random);
        let blob = triple_hash(&master, server_random, client_random);
        let mut mac_salt = Zeroizing::new([0u8; 16]);
        mac_salt.copy_from_slice(&blob[0..16]);
        let mut buf = Zeroizing::new(Vec::with_capacity(16 + 2 * RANDOM_LEN));
        buf.extend_from_slice(&blob[16..32]);
        buf.extend_from_slice(client_random);
        buf.extend_from_slice(server_random);
        Self {
            mac_salt,
            encryption: Zeroizing::new(md5(&buf)),
        }
    }

    /// MD5(MacSaltKey + pad2 + SHA1(MacSaltKey + pad1 + length + data)).
    pub(super) fn mac(&self, data: &[u8]) -> [u8; 16] {
        let mut sha = Sha1::new();
        sha.update(*self.mac_salt);
        sha.update([0x36u8; 40]);
        sha.update((data.len() as u32).to_le_bytes());
        sha.update(data);
        let inner = sha.finalize();
        let mut buf = Vec::with_capacity(16 + 48 + 20);
        buf.extend_from_slice(&*self.mac_salt);
        buf.extend_from_slice(&[0x5Cu8; 48]);
        buf.extend_from_slice(&inner);
        md5(&buf)
    }

    /// RC4 with the licensing encryption key; each blob starts a fresh stream.
    pub(super) fn rc4(&self, data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        Rc4::new(&*self.encryption).apply_keystream(&mut out);
        out
    }
}

/// Keep ASCII, replace anything else, cap the length, add the terminating zero.
fn ansi_name(name: &str) -> Vec<u8> {
    let mut v: Vec<u8> = name
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c as u8
            } else {
                b'?'
            }
        })
        .take(MAX_NAME_LEN)
        .collect();
    v.push(0);
    v
}

enum Phase {
    /// Nothing sent yet.
    Start,
    /// NEW_LICENSE_REQUEST sent; the server answers with a challenge or ends licensing.
    SentRequest(LicenseKeys),
    /// PLATFORM_CHALLENGE_RESPONSE sent; the server ends licensing.
    SentResponse,
    Done,
}

/// What the handshake does with a licensing PDU.
#[derive(Debug, PartialEq, Eq)]
pub enum LicenseAction {
    /// Send this licensing PDU (security header included) to the server.
    Send(Vec<u8>),
    /// Nothing to send; wait for the next PDU.
    Wait,
    /// Licensing is over; Demand Active follows.
    Done,
}

pub struct LicenseClient {
    phase: Phase,
    user: Vec<u8>,
    machine: Vec<u8>,
    client_random: [u8; RANDOM_LEN],
    premaster: Zeroizing<[u8; PREMASTER_LEN]>,
}

impl LicenseClient {
    pub fn new(user: &str, machine: &str) -> Result<Self, RemoteDesktopError> {
        let mut client_random = [0u8; RANDOM_LEN];
        let mut premaster = Zeroizing::new([0u8; PREMASTER_LEN]);
        getrandom::fill(&mut client_random)
            .and_then(|()| getrandom::fill(&mut *premaster))
            .map_err(|e| RemoteDesktopError::Io(format!("random numbers unavailable: {e}")))?;
        Ok(Self::with_randomness(
            user,
            machine,
            client_random,
            premaster,
        ))
    }

    /// For tests: fixed randoms.
    pub fn with_randomness(
        user: &str,
        machine: &str,
        client_random: [u8; RANDOM_LEN],
        premaster: Zeroizing<[u8; PREMASTER_LEN]>,
    ) -> Self {
        Self {
            phase: Phase::Start,
            user: ansi_name(user),
            machine: ansi_name(machine),
            client_random,
            premaster,
        }
    }

    pub fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Done)
    }

    /// Handle one licensing PDU (the body after the MCS header). Anything the exchange cannot
    /// continue with ends in the named error "This server asks for RDP licensing that NekoTerm
    /// cannot complete".
    pub fn handle(&mut self, body: &[u8]) -> Result<LicenseAction, RemoteDesktopError> {
        if self.is_done() {
            return Ok(LicenseAction::Wait);
        }
        let (msg_type, payload) = split_pdu(body).ok_or_else(unsupported)?;
        match (&self.phase, msg_type) {
            (_, ERROR_ALERT) => {
                let mut c = Cursor::new(payload);
                let code = c.u32().ok_or_else(unsupported)?;
                let transition = c.u32().ok_or_else(unsupported)?;
                let _info = c.blob().ok_or_else(unsupported)?;
                // As FreeRDP does: "valid client" ends licensing whatever the transition says;
                // for any other code the state transition decides. A Windows server without a
                // license server sends an error code with ST_NO_TRANSITION and goes on.
                if code == STATUS_VALID_CLIENT {
                    self.phase = Phase::Done;
                    return Ok(LicenseAction::Done);
                }
                match transition {
                    ST_NO_TRANSITION => {
                        self.phase = Phase::Done;
                        Ok(LicenseAction::Done)
                    }
                    ST_RESET_PHASE_TO_START => {
                        self.phase = Phase::Start;
                        Ok(LicenseAction::Wait)
                    }
                    ST_RESEND_LAST_MESSAGE => Ok(LicenseAction::Wait),
                    ST_TOTAL_ABORT => Err(unsupported()),
                    _ => Err(unsupported()), // an unknown transition is not guessed at
                }
            }
            (Phase::Start, LICENSE_REQUEST) => self.answer_request(payload),
            (Phase::SentRequest(_), PLATFORM_CHALLENGE) => self.answer_challenge(payload),
            (Phase::SentRequest(_) | Phase::SentResponse, NEW_LICENSE | UPGRADE_LICENSE) => {
                self.phase = Phase::Done;
                Ok(LicenseAction::Done)
            }
            _ => Err(unsupported()),
        }
    }

    fn answer_request(&mut self, payload: &[u8]) -> Result<LicenseAction, RemoteDesktopError> {
        let mut c = Cursor::new(payload);
        let server_random: [u8; RANDOM_LEN] = c
            .bytes(RANDOM_LEN)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(unsupported)?;
        // Product info: version, company name, product id (not needed, but checked for size).
        let _version = c.u32().ok_or_else(unsupported)?;
        for _ in 0..2 {
            let len = c.u32().ok_or_else(unsupported)? as usize;
            c.bytes(len).ok_or_else(unsupported)?;
        }
        let (key_ex_ty, _key_ex) = c.blob().ok_or_else(unsupported)?;
        let (cert_ty, cert) = c.blob().ok_or_else(unsupported)?;
        if key_ex_ty != 0x000D || cert_ty != BB_CERTIFICATE_BLOB {
            return Err(unsupported());
        }
        // The scope list is not needed.
        let key = parse_server_certificate(cert).ok_or_else(unsupported)?;
        let encrypted = key.encrypt(&self.premaster).ok_or_else(unsupported)?;

        let mut out = Vec::with_capacity(8 + RANDOM_LEN + encrypted.len() + 8 + 64);
        out.extend_from_slice(&KEY_EXCHANGE_ALG_RSA.to_le_bytes());
        out.extend_from_slice(&PLATFORM_ID.to_le_bytes());
        out.extend_from_slice(&self.client_random);
        let mut padded = encrypted;
        padded.resize(key.mod_len + 8, 0);
        push_blob(&mut out, BB_RANDOM_BLOB, &padded)?;
        push_blob(&mut out, BB_CLIENT_USER_NAME_BLOB, &self.user)?;
        push_blob(&mut out, BB_CLIENT_MACHINE_NAME_BLOB, &self.machine)?;
        let pdu = build_pdu(NEW_LICENSE_REQUEST, &out)?;

        let keys = LicenseKeys::derive(&self.premaster, &self.client_random, &server_random);
        self.phase = Phase::SentRequest(keys);
        Ok(LicenseAction::Send(pdu))
    }

    fn answer_challenge(&mut self, payload: &[u8]) -> Result<LicenseAction, RemoteDesktopError> {
        let Phase::SentRequest(keys) = &self.phase else {
            return Err(unsupported());
        };
        let mut c = Cursor::new(payload);
        let _connect_flags = c.u32().ok_or_else(unsupported)?;
        let (ty, encrypted) = c.blob().ok_or_else(unsupported)?;
        if ty != BB_ENCRYPTED_DATA_BLOB && ty != BB_DATA_BLOB {
            return Err(unsupported());
        }
        let mac: [u8; 16] = c
            .bytes(16)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(unsupported)?;
        let challenge = Zeroizing::new(keys.rc4(encrypted));
        let expected = keys.mac(&challenge);
        if expected.iter().zip(&mac).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return Err(unsupported());
        }

        // PLATFORM_CHALLENGE_RESPONSE_DATA, then the hardware id (platform id + MD5 of the machine name).
        let challenge_len = u16::try_from(challenge.len()).map_err(|_| unsupported())?;
        let mut response = Vec::with_capacity(8 + challenge.len());
        response.extend_from_slice(&PLATFORM_CHALLENGE_RESPONSE_VERSION.to_le_bytes());
        response.extend_from_slice(&OTHER_PLATFORM_CHALLENGE_TYPE.to_le_bytes());
        response.extend_from_slice(&LICENSE_DETAIL_DETAIL.to_le_bytes());
        response.extend_from_slice(&challenge_len.to_le_bytes());
        response.extend_from_slice(&challenge);
        let mut hwid = [0u8; 20];
        hwid[0..4].copy_from_slice(&PLATFORM_ID.to_le_bytes());
        hwid[4..20].copy_from_slice(&md5(&self.machine));
        let mut mac_input = response.clone();
        mac_input.extend_from_slice(&hwid);
        let response_mac = keys.mac(&mac_input);

        let mut out = Vec::with_capacity(response.len() + 20 + 16 + 8);
        push_blob(&mut out, BB_ENCRYPTED_DATA_BLOB, &keys.rc4(&response))?;
        push_blob(&mut out, BB_ENCRYPTED_DATA_BLOB, &keys.rc4(&hwid))?;
        out.extend_from_slice(&response_mac);
        let pdu = build_pdu(PLATFORM_CHALLENGE_RESPONSE, &out)?;
        self.phase = Phase::SentResponse;
        Ok(LicenseAction::Send(pdu))
    }
}

/// Decoder entry for fuzzing: feeds one body to a fresh client. No panic is the whole contract.
pub fn fuzz_license_pdu(data: &[u8]) {
    let mut client = LicenseClient::with_randomness(
        "user",
        "machine",
        [7u8; RANDOM_LEN],
        Zeroizing::new([9u8; PREMASTER_LEN]),
    );
    let _ = client.handle(data);
    // And once more after a request has been answered, so the later states are reached too.
    let _ = client.handle(data);
}

#[cfg(test)]
pub(super) mod test_support {
    //! A licensing server for tests: a fixed RSA key built from two Mersenne primes (so the test
    //! can decrypt without a prime generator), the LICENSE_REQUEST the way xrdp 0.9.21 sends it,
    //! and the decoding of what the client answers.
    use super::*;
    use num_bigint::BigInt;

    pub const SERVER_RANDOM: [u8; 32] = [
        0x7b, 0x3c, 0x31, 0xa6, 0xae, 0xe8, 0x74, 0xf6, 0xb4, 0xa5, 0x03, 0x90, 0xe7, 0xc2, 0xc7,
        0x39, 0xba, 0x53, 0x1c, 0x30, 0x54, 0x6e, 0x90, 0x05, 0xd0, 0x05, 0xce, 0x44, 0x18, 0x91,
        0x83, 0x81,
    ];

    fn primes() -> (BigUint, BigUint) {
        (
            (BigUint::from(1u8) << 521u32) - 1u8,
            (BigUint::from(1u8) << 607u32) - 1u8,
        )
    }

    pub fn modulus() -> BigUint {
        let (p, q) = primes();
        p * q
    }

    fn private_exponent() -> BigUint {
        let (p, q) = primes();
        let phi = BigInt::from((p - 1u8) * (q - 1u8));
        // Extended Euclid for 65537^-1 mod phi.
        let (mut r0, mut r1) = (phi.clone(), BigInt::from(65_537u32));
        let (mut t0, mut t1) = (BigInt::from(0), BigInt::from(1));
        while r1 != BigInt::from(0) {
            let qt = &r0 / &r1;
            let r2 = &r0 - &qt * &r1;
            let t2 = &t0 - &qt * &t1;
            (r0, r1, t0, t1) = (r1, r2, t1, t2);
        }
        let d = ((t0 % &phi) + &phi) % &phi;
        d.to_biguint().unwrap()
    }

    pub fn decrypt_premaster(encrypted_le: &[u8]) -> [u8; 48] {
        let c = BigUint::from_bytes_le(encrypted_le);
        let m = c.modpow(&private_exponent(), &modulus()).to_bytes_le();
        let mut out = [0u8; 48];
        out[..m.len()].copy_from_slice(&m);
        out
    }

    /// The certificate blob: a proprietary certificate with the test key.
    pub fn proprietary_certificate() -> Vec<u8> {
        let n = modulus().to_bytes_le();
        let key_len = n.len() + 8;
        let mut key = Vec::new();
        key.extend_from_slice(&0x3141_5352u32.to_le_bytes());
        key.extend_from_slice(&(key_len as u32).to_le_bytes());
        key.extend_from_slice(&(modulus().bits() as u32).to_le_bytes());
        key.extend_from_slice(&((n.len() - 1) as u32).to_le_bytes());
        key.extend_from_slice(&65_537u32.to_le_bytes());
        key.extend_from_slice(&n);
        key.extend_from_slice(&[0u8; 8]);
        let mut cert = Vec::new();
        cert.extend_from_slice(&1u32.to_le_bytes());
        cert.extend_from_slice(&1u32.to_le_bytes());
        cert.extend_from_slice(&1u32.to_le_bytes());
        cert.extend_from_slice(&6u16.to_le_bytes());
        cert.extend_from_slice(&(key.len() as u16).to_le_bytes());
        cert.extend_from_slice(&key);
        cert.extend_from_slice(&8u16.to_le_bytes());
        cert.extend_from_slice(&72u16.to_le_bytes());
        cert.extend_from_slice(&[0xAA; 72]);
        cert
    }

    /// LICENSE_REQUEST as a server sends it, with the license flag and the message length in the
    /// security header's two flag words, as xrdp does.
    pub fn license_request(cert: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&SERVER_RANDOM);
        p.extend_from_slice(&0x0004_0000u32.to_le_bytes());
        let company: Vec<u8> = "Microsoft Corporation\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        p.extend_from_slice(&(company.len() as u32).to_le_bytes());
        p.extend_from_slice(&company);
        p.extend_from_slice(&4u32.to_le_bytes());
        p.extend_from_slice(b"A02\0");
        push_blob(&mut p, 0x000D, &1u32.to_le_bytes()).unwrap();
        push_blob(&mut p, BB_CERTIFICATE_BLOB, cert).unwrap();
        p.extend_from_slice(&1u32.to_le_bytes());
        push_blob(&mut p, 0x000E, b"microsoft.com\0").unwrap();
        let mut pdu = build_pdu(LICENSE_REQUEST, &p).unwrap();
        pdu[0..2].copy_from_slice(&0x0080u16.to_le_bytes());
        let size = pdu.len() as u16 - 4;
        pdu[2..4].copy_from_slice(&size.to_le_bytes());
        pdu[5] = 0x02;
        pdu
    }

    /// An error alert as Windows and xrdp send it: ST_NO_TRANSITION.
    pub fn error_alert(code: u32) -> Vec<u8> {
        error_alert_with(code, super::ST_NO_TRANSITION)
    }

    pub fn error_alert_with(code: u32, transition: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&code.to_le_bytes());
        p.extend_from_slice(&transition.to_le_bytes());
        push_blob(&mut p, 0x0004, &[]).unwrap();
        build_pdu(ERROR_ALERT, &p).unwrap()
    }

    pub fn platform_challenge(keys: &LicenseKeys, challenge: &[u8]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0u32.to_le_bytes());
        push_blob(&mut p, BB_ENCRYPTED_DATA_BLOB, &keys.rc4(challenge)).unwrap();
        p.extend_from_slice(&keys.mac(challenge));
        build_pdu(PLATFORM_CHALLENGE, &p).unwrap()
    }

    pub fn simple(msg_type: u8) -> Vec<u8> {
        build_pdu(msg_type, &[]).unwrap()
    }

    /// What the client's NEW_LICENSE_REQUEST holds, decoded.
    pub struct DecodedRequest {
        pub client_random: [u8; 32],
        pub premaster: [u8; 48],
        pub user: Vec<u8>,
        pub machine: Vec<u8>,
        pub padded_len: usize,
    }

    pub fn decode_new_license_request(pdu: &[u8]) -> DecodedRequest {
        let (ty, payload) = split_pdu(pdu).expect("a licensing PDU");
        assert_eq!(ty, NEW_LICENSE_REQUEST);
        let mut c = Cursor::new(payload);
        assert_eq!(c.u32().unwrap(), KEY_EXCHANGE_ALG_RSA);
        assert_eq!(c.u32().unwrap(), PLATFORM_ID);
        let client_random: [u8; 32] = c.bytes(32).unwrap().try_into().unwrap();
        let (t, enc) = c.blob().unwrap();
        assert_eq!(t, BB_RANDOM_BLOB);
        assert!(
            enc[enc.len() - 8..].iter().all(|b| *b == 0),
            "8 zero pad bytes"
        );
        let (t, user) = c.blob().unwrap();
        assert_eq!(t, BB_CLIENT_USER_NAME_BLOB);
        let (t, machine) = c.blob().unwrap();
        assert_eq!(t, BB_CLIENT_MACHINE_NAME_BLOB);
        assert!(c.data.is_empty(), "nothing after the machine name");
        DecodedRequest {
            client_random,
            premaster: decrypt_premaster(&enc[..enc.len() - 8]),
            user: user.to_vec(),
            machine: machine.to_vec(),
            padded_len: enc.len(),
        }
    }

    /// The server's check of a PLATFORM_CHALLENGE_RESPONSE: returns the decrypted challenge.
    pub fn check_challenge_response(keys: &LicenseKeys, pdu: &[u8], machine: &[u8]) -> Vec<u8> {
        let (ty, payload) = split_pdu(pdu).expect("a licensing PDU");
        assert_eq!(ty, PLATFORM_CHALLENGE_RESPONSE);
        let mut c = Cursor::new(payload);
        let (t1, enc_resp) = c.blob().unwrap();
        let (t2, enc_hwid) = c.blob().unwrap();
        assert_eq!((t1, t2), (BB_ENCRYPTED_DATA_BLOB, BB_ENCRYPTED_DATA_BLOB));
        let mac = c.bytes(16).unwrap();
        assert!(c.data.is_empty());
        let resp = keys.rc4(enc_resp);
        let hwid = keys.rc4(enc_hwid);
        assert_eq!(hwid.len(), 20);
        assert_eq!(&hwid[4..], &md5(machine));
        let mut input = resp.clone();
        input.extend_from_slice(&hwid);
        assert_eq!(
            keys.mac(&input),
            mac,
            "MAC over response data and hardware id"
        );
        assert_eq!(
            &resp[0..2],
            &PLATFORM_CHALLENGE_RESPONSE_VERSION.to_le_bytes()
        );
        let n = usize::from(u16::from_le_bytes([resp[6], resp[7]]));
        assert_eq!(resp.len(), 8 + n);
        resp[8..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn client() -> LicenseClient {
        LicenseClient::with_randomness(
            "neko",
            "NekoTerm",
            [0x11; 32],
            Zeroizing::new({
                let mut p = [0u8; 48];
                for (i, b) in p.iter_mut().enumerate() {
                    *b = (i as u8).wrapping_mul(5).wrapping_add(3);
                }
                p
            }),
        )
    }

    #[test]
    fn answers_the_xrdp_license_request_with_a_new_license_request_the_server_can_open() {
        let mut c = client();
        let LicenseAction::Send(pdu) = c
            .handle(&license_request(&proprietary_certificate()))
            .unwrap()
        else {
            panic!("expected an answer");
        };
        let req = decode_new_license_request(&pdu);
        assert_eq!(req.client_random, [0x11; 32]);
        assert_eq!(req.premaster, *c.premaster);
        assert_eq!(req.user, b"neko\0");
        assert_eq!(req.machine, b"NekoTerm\0");
        assert_eq!(req.padded_len, modulus().to_bytes_le().len() + 8);
        // The preamble: message type, version 3 plus the extended-error flag, total length.
        assert_eq!(&pdu[0..4], &[0x80, 0x00, 0x00, 0x00]);
        assert_eq!(pdu[4], NEW_LICENSE_REQUEST);
        assert_eq!(pdu[5], 0x83);
        assert_eq!(
            usize::from(u16::from_le_bytes([pdu[6], pdu[7]])),
            pdu.len() - 4
        );
        // Then the server ends licensing the way xrdp does.
        assert_eq!(
            c.handle(&error_alert(STATUS_VALID_CLIENT)).unwrap(),
            LicenseAction::Done
        );
        assert!(c.is_done());
    }

    #[test]
    fn answers_a_platform_challenge_and_accepts_new_license() {
        let mut c = client();
        let LicenseAction::Send(pdu) = c
            .handle(&license_request(&proprietary_certificate()))
            .unwrap()
        else {
            panic!()
        };
        let req = decode_new_license_request(&pdu);
        let keys = LicenseKeys::derive(&req.premaster, &req.client_random, &SERVER_RANDOM);
        let challenge: Vec<u8> = "TEST\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let LicenseAction::Send(resp) = c.handle(&platform_challenge(&keys, &challenge)).unwrap()
        else {
            panic!("expected the challenge response")
        };
        assert_eq!(
            check_challenge_response(&keys, &resp, &req.machine),
            challenge
        );
        assert_eq!(c.handle(&simple(NEW_LICENSE)).unwrap(), LicenseAction::Done);
    }

    #[test]
    fn upgrade_license_ends_licensing_too() {
        let mut c = client();
        let _ = c
            .handle(&license_request(&proprietary_certificate()))
            .unwrap();
        assert_eq!(
            c.handle(&simple(UPGRADE_LICENSE)).unwrap(),
            LicenseAction::Done
        );
    }

    #[test]
    fn valid_client_alert_at_once_needs_no_answer() {
        let mut c = client();
        assert_eq!(
            c.handle(&error_alert(STATUS_VALID_CLIENT)).unwrap(),
            LicenseAction::Done
        );
    }

    #[test]
    fn a_challenge_with_a_wrong_mac_and_other_refusals_get_the_named_error() {
        let named = |r: Result<LicenseAction, RemoteDesktopError>| {
            assert!(r.unwrap_err().to_string().contains(LICENSING_UNSUPPORTED));
        };
        // Refusal alert (NO_LICENSE).
        named(client().handle(&error_alert_with(2, ST_TOTAL_ABORT)));
        // Challenge before any request.
        named(client().handle(&simple(PLATFORM_CHALLENGE)));
        // Wrong MAC.
        let mut c = client();
        let LicenseAction::Send(pdu) = c
            .handle(&license_request(&proprietary_certificate()))
            .unwrap()
        else {
            panic!()
        };
        let req = decode_new_license_request(&pdu);
        let keys = LicenseKeys::derive(&req.premaster, &req.client_random, &SERVER_RANDOM);
        let mut bad = platform_challenge(&keys, b"challenge");
        let last = bad.len() - 1;
        bad[last] ^= 1;
        named(c.handle(&bad));
        // Certificate that is not usable.
        let mut cert = proprietary_certificate();
        cert[0] = 9;
        named(client().handle(&license_request(&cert)));
    }

    #[test]
    fn every_truncation_and_bit_flip_of_a_request_is_handled_without_panic() {
        let full = license_request(&proprietary_certificate());
        for len in 0..full.len() {
            let _ = client().handle(&full[..len]);
        }
        // Lengths inside the blobs: a header that claims more than there is.
        for i in 8..full.len().min(120) {
            let mut m = full.clone();
            m[i] = 0xFF;
            let _ = client().handle(&m);
            fuzz_license_pdu(&m);
        }
    }

    #[test]
    fn rejects_keys_that_are_too_small_or_too_large() {
        let mut cert = proprietary_certificate();
        // key length field: a 4-byte modulus cannot carry 48 bytes.
        let off = 4 + 4 + 4 + 2 + 2 + 4;
        cert[off..off + 4].copy_from_slice(&12u32.to_le_bytes());
        assert!(parse_server_certificate(&cert).is_none());
        cert[off..off + 4].copy_from_slice(&0x00FF_FFFFu32.to_le_bytes());
        assert!(parse_server_certificate(&cert).is_none());
    }

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        if body.len() < 128 {
            v.push(body.len() as u8);
        } else if body.len() < 256 {
            v.extend_from_slice(&[0x81, body.len() as u8]);
        } else {
            v.extend_from_slice(&[0x82, (body.len() >> 8) as u8, body.len() as u8]);
        }
        v.extend_from_slice(body);
        v
    }

    /// The smallest DER that `extract_subject_public_key` accepts:
    /// Certificate { TBS { version, serial, sigalg, issuer, validity, subject, SPKI } }.
    /// `key` is the SubjectPublicKey bit string content (an RSAPublicKey for an RSA key).
    fn x509_with_public_key(key: &[u8]) -> Vec<u8> {
        let mut bits = vec![0u8];
        bits.extend_from_slice(key);
        let spki = tlv(
            0x30,
            &[
                tlv(
                    0x30,
                    &[
                        tlv(
                            0x06,
                            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01],
                        ),
                        vec![5, 0],
                    ]
                    .concat(),
                ),
                tlv(0x03, &bits),
            ]
            .concat(),
        );
        let version = tlv(0xA0, &tlv(0x02, &[2]));
        let serial = tlv(0x02, &[1]);
        let alg = tlv(0x30, &[tlv(0x06, &[0x2a]), vec![5, 0]].concat());
        let name = tlv(0x30, &[]);
        let validity = tlv(
            0x30,
            &[tlv(0x17, b"200101000000Z"), tlv(0x17, b"400101000000Z")].concat(),
        );
        let tbs = tlv(
            0x30,
            &[
                version,
                serial,
                alg.clone(),
                name.clone(),
                validity,
                name,
                spki,
            ]
            .concat(),
        );
        tlv(0x30, &[tbs, alg, tlv(0x03, &[0, 1, 2])].concat())
    }

    fn x509_rsa(n: &BigUint) -> Vec<u8> {
        let mut n_be = vec![0u8];
        n_be.extend_from_slice(&n.to_bytes_be());
        x509_with_public_key(&tlv(
            0x30,
            &[tlv(0x02, &n_be), tlv(0x02, &[1, 0, 1])].concat(),
        ))
    }

    fn chain_blob(certs: &[Vec<u8>]) -> Vec<u8> {
        let mut blob = Vec::new();
        blob.extend_from_slice(&0x8000_0002u32.to_le_bytes());
        blob.extend_from_slice(&(certs.len() as u32).to_le_bytes());
        for c in certs {
            blob.extend_from_slice(&(c.len() as u32).to_le_bytes());
            blob.extend_from_slice(c);
        }
        blob
    }

    #[test]
    fn x509_chain_with_one_certificate_gives_its_rsa_key() {
        let key = parse_server_certificate(&chain_blob(&[x509_rsa(&modulus())]))
            .expect("an RSA key from the X.509 certificate");
        assert_eq!(key.n, modulus());
        assert_eq!(key.e, BigUint::from(65_537u32));
    }

    /// The key is the last certificate's (as FreeRDP reads it), not the one before it.
    #[test]
    fn x509_chain_takes_the_last_certificate_then_the_one_before() {
        let other = modulus() + 2u8;
        let chain = chain_blob(&[x509_rsa(&other), x509_rsa(&modulus())]);
        assert_eq!(parse_server_certificate(&chain).unwrap().n, modulus());
        let chain = chain_blob(&[x509_rsa(&modulus()), x509_rsa(&other)]);
        assert_eq!(parse_server_certificate(&chain).unwrap().n, other);
        // The last one holds no RSA key (an EC point here): the one before it is used.
        let not_rsa = x509_with_public_key(&[4, 1, 2, 3]);
        let chain = chain_blob(&[x509_rsa(&other), x509_rsa(&modulus()), not_rsa]);
        assert_eq!(parse_server_certificate(&chain).unwrap().n, modulus());
    }

    #[test]
    fn error_alert_state_transitions_are_honored() {
        // Any error code with ST_NO_TRANSITION: licensing is over, Demand Active follows.
        for code in [0x2u32, 0x6, 0x8, 0xB] {
            let mut c = client();
            assert_eq!(
                c.handle(&error_alert_with(code, ST_NO_TRANSITION)).unwrap(),
                LicenseAction::Done,
                "code {code}"
            );
        }
        // ST_TOTAL_ABORT and an unknown transition: the named error.
        for tr in [ST_TOTAL_ABORT, 9] {
            let r = client().handle(&error_alert_with(2, tr));
            assert!(r.unwrap_err().to_string().contains(LICENSING_UNSUPPORTED));
        }
        // ST_RESEND_LAST_MESSAGE: wait. ST_RESET_PHASE_TO_START: start over (a new request is answered).
        let mut c = client();
        let _ = c
            .handle(&license_request(&proprietary_certificate()))
            .unwrap();
        assert_eq!(
            c.handle(&error_alert_with(3, ST_RESEND_LAST_MESSAGE))
                .unwrap(),
            LicenseAction::Wait
        );
        assert_eq!(
            c.handle(&error_alert_with(3, ST_RESET_PHASE_TO_START))
                .unwrap(),
            LicenseAction::Wait
        );
        assert!(matches!(
            c.handle(&license_request(&proprietary_certificate()))
                .unwrap(),
            LicenseAction::Send(_)
        ));
    }

    /// Only a PDU with a valid preamble counts as licensing; anything else is passed over as before.
    #[test]
    fn a_pdu_that_only_has_the_license_bit_in_its_length_is_not_licensing() {
        // A share-data PDU whose total length (0x0080 + n) has bit 7 set.
        let mut data_pdu = vec![0x80u8, 0x00, 0x17, 0x00, 0xEA, 0x03];
        data_pdu.resize(0x80, 0);
        assert!(!is_license_pdu(&data_pdu));
        // Right flag and message type, but version 0, an unknown type, or a size past the body.
        let good = error_alert(STATUS_VALID_CLIENT);
        assert!(is_license_pdu(&good));
        let mut bad = good.clone();
        bad[5] = 0x80;
        assert!(!is_license_pdu(&bad), "version nibble 0");
        let mut bad = good.clone();
        bad[4] = 0x77;
        assert!(!is_license_pdu(&bad), "unknown message type");
        let mut bad = good.clone();
        bad[6] = 0xFF;
        assert!(!is_license_pdu(&bad), "size past the body");
        // xrdp's own request: version 2, the message length in the high flag word.
        assert!(is_license_pdu(&license_request(&proprietary_certificate())));
    }

    /// Key derivation against a fixed vector. No published vector exists to take (MS-RDPELE has
    /// no numeric example for it and FreeRDP's tests have none): this one was computed with an
    /// independent implementation (PowerShell and .NET MD5 and SHA-1 following MS-RDPELE 5.1.3 and
    /// FreeRDP's security.c), not with this code.
    #[test]
    fn key_derivation_matches_an_independently_computed_vector() {
        fn hex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        }
        let mut pm = [0u8; 48];
        for (i, b) in pm.iter_mut().enumerate() {
            *b = ((i * 3 + 1) % 256) as u8;
        }
        let mut cr = [0u8; 32];
        let mut sr = [0u8; 32];
        for i in 0..32 {
            cr[i] = (0xA0 + i) as u8;
            sr[i] = ((0x40 + i * 7) % 256) as u8;
        }
        let master = triple_hash(&pm, &cr, &sr);
        assert_eq!(
            &master[..],
            &hex(
                "b71ebac8f98fcd49d824f28597fd720979a74661be067e16604a5fcc4bc62653add2261d66feb8d1b3ff486d711536ea"
            )[..]
        );
        let blob = triple_hash(&master, &sr, &cr);
        assert_eq!(
            &blob[..],
            &hex(
                "5ba78360e69a7cc9adad88e001f233fe5bda012a535881e727e39de90e054ce5af451d051562fc6ce390d1fa0616b8f2"
            )[..]
        );
        let keys = LicenseKeys::derive(&pm, &cr, &sr);
        assert_eq!(
            &keys.mac_salt[..],
            &hex("5ba78360e69a7cc9adad88e001f233fe")[..]
        );
        assert_eq!(
            &keys.encryption[..],
            &hex("ac0b31b3c210b02ee11a2aafcd5caf4f")[..]
        );
        assert_eq!(
            keys.mac(b"licensing!").to_vec(),
            hex("f71210c3e617d410068039ac87957440")
        );
    }
}
