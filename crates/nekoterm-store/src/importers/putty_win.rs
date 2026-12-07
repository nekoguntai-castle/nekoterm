//! Live Windows Registry reader for PuTTY sessions (`HKCU\Software\SimonTatham\PuTTY\Sessions`).

use crate::error::Result;
use crate::importers::ParsedImport;

#[cfg(windows)]
const PUTTY_SESSIONS_KEY: &str = r"Software\SimonTatham\PuTTY\Sessions";
#[cfg(windows)]
const MAX_VALUES_PER_SESSION: usize = 256;
#[cfg(windows)]
const MAX_REG_VALUE_BYTES: usize = 32 * 1024;

/// Returns `true` when the Windows Registry has at least one importable PuTTY session.
#[cfg(windows)]
pub fn has_live_putty_sessions() -> bool {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    use crate::importers::common::MAX_BOOKMARKS;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(sessions) = hkcu.open_subkey(PUTTY_SESSIONS_KEY) else {
        return false;
    };
    for name in sessions.enum_keys().flatten().take(MAX_BOOKMARKS) {
        let decoded = crate::importers::putty::percent_decode_name(&name);
        if !decoded.eq_ignore_ascii_case("Default Settings") {
            return true;
        }
        if let Ok(sub) = sessions.open_subkey(&name) {
            if let Ok(host) = sub.get_value::<String, _>("HostName") {
                if !host.trim().is_empty() {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(windows)]
fn decode_reg_sz_bytes(bytes: &[u8]) -> String {
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Read PuTTY sessions directly from `HKCU\Software\SimonTatham\PuTTY\Sessions`.
#[cfg(windows)]
pub fn load_live_putty_sessions() -> Result<ParsedImport> {
    use std::collections::HashMap;
    use winreg::enums::{RegType, HKEY_CURRENT_USER};
    use winreg::RegKey;

    use crate::error::Error;
    use crate::importers::common::MAX_BOOKMARKS;
    use crate::importers::putty::{map_records, PuttySessionRecord};
    use crate::importers::CompetitorFormat;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let sessions = hkcu.open_subkey(PUTTY_SESSIONS_KEY).map_err(|e| {
        Error::Invalid(format!("no PuTTY sessions found in Windows Registry ({e})"))
    })?;

    let mut records = Vec::new();
    for key_name in sessions.enum_keys().flatten().take(MAX_BOOKMARKS) {
        let Ok(sub) = sessions.open_subkey(&key_name) else {
            continue;
        };
        let mut strings = HashMap::new();
        let mut dwords = HashMap::new();
        let mut has_proxy_password = false;
        for (val_name, val) in sub.enum_values().flatten().take(MAX_VALUES_PER_SESSION) {
            let lower = val_name.to_ascii_lowercase();
            match val.vtype {
                RegType::REG_SZ | RegType::REG_EXPAND_SZ => {
                    if lower == "proxypassword" {
                        if val.bytes.len() > MAX_REG_VALUE_BYTES
                            || !decode_reg_sz_bytes(&val.bytes).trim().is_empty()
                        {
                            has_proxy_password = true;
                        }
                        continue;
                    }
                    if val.bytes.len() > MAX_REG_VALUE_BYTES {
                        continue;
                    }
                    strings.insert(lower, decode_reg_sz_bytes(&val.bytes));
                }
                RegType::REG_DWORD if val.bytes.len() >= 4 => {
                    let n = u32::from_le_bytes([
                        val.bytes[0],
                        val.bytes[1],
                        val.bytes[2],
                        val.bytes[3],
                    ]);
                    dwords.insert(lower, n);
                }
                _ => {}
            }
        }
        records.push(PuttySessionRecord {
            raw_name: key_name,
            strings,
            dwords,
            has_proxy_password,
        });
    }

    map_records(CompetitorFormat::PuttyRegistry, records)
}

/// Always `false` on non-Windows platforms.
#[cfg(not(windows))]
pub fn has_live_putty_sessions() -> bool {
    false
}

/// Returns an error on non-Windows platforms.
#[cfg(not(windows))]
pub fn load_live_putty_sessions() -> Result<ParsedImport> {
    Err(crate::error::Error::Invalid(
        "reading the PuTTY Windows Registry is only supported on Windows".into(),
    ))
}
