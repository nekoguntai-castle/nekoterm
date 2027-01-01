//! Pure hex payload parser, canonical formatter, and framing/checksum suffixes for serial sends.

use std::fmt;

/// Hard upper bound on a single Send-Hex payload (64 KiB).
pub const MAX_HEX_PAYLOAD_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HexSuffix {
    #[default]
    None,
    Cr,
    Lf,
    CrLf,
    Crc16Modbus,
    Xor8,
}

impl HexSuffix {
    pub const ALL: [HexSuffix; 6] = [
        HexSuffix::None,
        HexSuffix::Cr,
        HexSuffix::Lf,
        HexSuffix::CrLf,
        HexSuffix::Crc16Modbus,
        HexSuffix::Xor8,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HexSuffix::None => "none",
            HexSuffix::Cr => "cr",
            HexSuffix::Lf => "lf",
            HexSuffix::CrLf => "crlf",
            HexSuffix::Crc16Modbus => "crc16_modbus",
            HexSuffix::Xor8 => "xor8",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "none" => Some(HexSuffix::None),
            "cr" => Some(HexSuffix::Cr),
            "lf" => Some(HexSuffix::Lf),
            "crlf" => Some(HexSuffix::CrLf),
            "crc16_modbus" => Some(HexSuffix::Crc16Modbus),
            "xor8" => Some(HexSuffix::Xor8),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            HexSuffix::None => "Raw",
            HexSuffix::Cr => "CR",
            HexSuffix::Lf => "LF",
            HexSuffix::CrLf => "CRLF",
            HexSuffix::Crc16Modbus => "CRC16",
            HexSuffix::Xor8 => "XOR8",
        }
    }
}

/// Parse error for hex input. Never echoes the input string so secrets cannot leak into logs/UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HexParseError {
    Empty,
    OddNibbles { at_byte: usize },
    InvalidChar { at_byte: usize },
    TooLarge { max: usize },
}

impl fmt::Display for HexParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HexParseError::Empty => write!(f, "Enter at least one hex byte."),
            HexParseError::OddNibbles { at_byte } => {
                write!(f, "Incomplete hex byte near position {}.", at_byte + 1)
            }
            HexParseError::InvalidChar { at_byte } => {
                write!(f, "Invalid hex character at position {}.", at_byte + 1)
            }
            HexParseError::TooLarge { max } => {
                write!(f, "Hex payload exceeds the {max}-byte limit.")
            }
        }
    }
}

impl std::error::Error for HexParseError {}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_separator(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b':' | b'-' | b';')
}

/// Parse a hex string into raw bytes.
///
/// Accepts space/comma/colon/hyphen/semicolon-separated bytes (`01 03 00 0A`), continuous
/// even-length hex (`0103000A`), `0x`/`0X` prefixes (`0x01, 0x03`), and `\x`/`\X` escapes
/// (`\x01\x03`).
pub fn parse_hex(input: &str) -> Result<Vec<u8>, HexParseError> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && is_separator(bytes[i]) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        // Handle `\xHH` / `\XHH` escape sequences (may be chained like `\x01\x03`).
        if bytes[i] == b'\\' {
            if i + 1 >= bytes.len() || !matches!(bytes[i + 1], b'x' | b'X') {
                return Err(HexParseError::InvalidChar { at_byte: i });
            }
            if i + 3 >= bytes.len() {
                return Err(HexParseError::OddNibbles { at_byte: i });
            }
            let hi =
                hex_nibble(bytes[i + 2]).ok_or(HexParseError::InvalidChar { at_byte: i + 2 })?;
            let lo =
                hex_nibble(bytes[i + 3]).ok_or(HexParseError::InvalidChar { at_byte: i + 3 })?;
            if out.len() >= MAX_HEX_PAYLOAD_BYTES {
                return Err(HexParseError::TooLarge {
                    max: MAX_HEX_PAYLOAD_BYTES,
                });
            }
            out.push((hi << 4) | lo);
            i += 4;
            continue;
        }

        // Optional `0x` / `0X` prefix at the start of a token.
        let token_start = i;
        if bytes[i] == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
            i += 2;
            if i >= bytes.len() || is_separator(bytes[i]) || bytes[i] == b'\\' {
                return Err(HexParseError::OddNibbles {
                    at_byte: token_start,
                });
            }
        }

        // Consume a run of hex digits until separator or `\` escape.
        let digits_start = i;
        while i < bytes.len() && !is_separator(bytes[i]) && bytes[i] != b'\\' {
            if hex_nibble(bytes[i]).is_none() {
                return Err(HexParseError::InvalidChar { at_byte: i });
            }
            i += 1;
        }
        let digit_len = i - digits_start;
        if digit_len == 0 || !digit_len.is_multiple_of(2) {
            return Err(HexParseError::OddNibbles {
                at_byte: digits_start,
            });
        }
        let add = digit_len / 2;
        if out.len().saturating_add(add) > MAX_HEX_PAYLOAD_BYTES {
            return Err(HexParseError::TooLarge {
                max: MAX_HEX_PAYLOAD_BYTES,
            });
        }
        let mut j = digits_start;
        while j < i {
            let hi = hex_nibble(bytes[j]).unwrap_or(0);
            let lo = hex_nibble(bytes[j + 1]).unwrap_or(0);
            out.push((hi << 4) | lo);
            j += 2;
        }
    }

    if out.is_empty() {
        return Err(HexParseError::Empty);
    }
    Ok(out)
}

/// Pure-Rust CRC-16/MODBUS (`poly = 0xA001`, `init = 0xFFFF`).
pub fn crc16_modbus(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in bytes {
        crc ^= u16::from(b);
        for _ in 0..8 {
            if crc & 0x0001 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Append the configured framing or checksum suffix to `bytes`.
pub fn apply_suffix(bytes: &mut Vec<u8>, suffix: HexSuffix) {
    match suffix {
        HexSuffix::None => {}
        HexSuffix::Cr => bytes.push(b'\r'),
        HexSuffix::Lf => bytes.push(b'\n'),
        HexSuffix::CrLf => bytes.extend_from_slice(b"\r\n"),
        HexSuffix::Crc16Modbus => {
            let crc = crc16_modbus(bytes);
            // Modbus RTU appends CRC-16 little-endian: [lo, hi].
            bytes.push((crc & 0xFF) as u8);
            bytes.push((crc >> 8) as u8);
        }
        HexSuffix::Xor8 => {
            let xor = bytes.iter().fold(0u8, |acc, &b| acc ^ b);
            bytes.push(xor);
        }
    }
}

/// Format bytes as canonical uppercase space-separated hex (`"01 03 00 0A"`).
pub fn format_hex_canonical(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len().saturating_mul(3));
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{b:02X}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_hex_formats() {
        assert_eq!(
            parse_hex("01 03 00 00 00 0A").unwrap(),
            vec![0x01, 0x03, 0x00, 0x00, 0x00, 0x0A]
        );
        assert_eq!(
            parse_hex("01030000000a").unwrap(),
            vec![0x01, 0x03, 0x00, 0x00, 0x00, 0x0A]
        );
        assert_eq!(
            parse_hex("0x01, 0X03, 0x00:0x0a-0xFF").unwrap(),
            vec![0x01, 0x03, 0x00, 0x0A, 0xFF]
        );
        assert_eq!(parse_hex(r"\x01\x03\X0a").unwrap(), vec![0x01, 0x03, 0x0A]);
        assert_eq!(
            parse_hex("  DE:AD-BE,EF ; \n 01 ").unwrap(),
            vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01]
        );
    }

    #[test]
    fn rejects_invalid_hex_without_leaking_input() {
        assert_eq!(parse_hex("   "), Err(HexParseError::Empty));
        assert!(matches!(
            parse_hex("01 2"),
            Err(HexParseError::OddNibbles { .. })
        ));
        assert!(matches!(
            parse_hex("0x"),
            Err(HexParseError::OddNibbles { .. })
        ));
        assert!(matches!(
            parse_hex(r"\x1"),
            Err(HexParseError::OddNibbles { .. })
        ));
        let secret = "01 02 SECRET_TOKEN";
        let err = parse_hex(secret).unwrap_err();
        assert!(matches!(err, HexParseError::InvalidChar { .. }));
        assert!(!err.to_string().contains("SECRET_TOKEN"));

        let oversized = "AA".repeat(MAX_HEX_PAYLOAD_BYTES + 1);
        assert_eq!(
            parse_hex(&oversized),
            Err(HexParseError::TooLarge {
                max: MAX_HEX_PAYLOAD_BYTES
            })
        );
    }

    #[test]
    fn applies_suffixes_and_modbus_crc16() {
        let mut frame = parse_hex("01 03 00 00 00 0A").unwrap();
        apply_suffix(&mut frame, HexSuffix::Crc16Modbus);
        assert_eq!(frame, vec![0x01, 0x03, 0x00, 0x00, 0x00, 0x0A, 0xC5, 0xCD]);
        assert_eq!(format_hex_canonical(&frame), "01 03 00 00 00 0A C5 CD");

        let mut xor = vec![0x10, 0x20, 0x05];
        apply_suffix(&mut xor, HexSuffix::Xor8);
        assert_eq!(xor, vec![0x10, 0x20, 0x05, 0x35]);

        let mut crlf = vec![0x41];
        apply_suffix(&mut crlf, HexSuffix::CrLf);
        assert_eq!(crlf, vec![0x41, b'\r', b'\n']);
    }
}
