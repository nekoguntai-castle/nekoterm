//! Port enumeration with human-readable descriptions.

use serialport::{SerialPortInfo, SerialPortType};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortKind {
    Usb {
        vid: u16,
        pid: u16,
        serial_number: Option<String>,
        manufacturer: Option<String>,
        product: Option<String>,
    },
    Pci,
    Bluetooth,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    /// What to open (`/dev/ttyUSB0`, `COM3`).
    pub name: String,
    pub kind: PortKind,
    /// One line for a picker: kind, ids, manufacturer, product, serial number. Device-supplied
    /// strings are untrusted: control characters are removed and the length is capped.
    pub description: String,
}

/// Device-supplied text made safe to show: printable characters only, no bidi or zero-width
/// controls (the SSH prompter's `Untrusted` rule, see `stream::text`), at most 64 of them.
fn clean(s: &str) -> String {
    crate::stream::text::clean_line(s, 64)
}

/// Who a USB serial device is, as far as the system tells: used to avoid attaching a session
/// to a different device that took over the port name after an unplug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortIdentity {
    pub vid: u16,
    pub pid: u16,
    pub serial_number: Option<String>,
}

impl std::fmt::Display for PortIdentity {
    /// Ids only (the serial number is not shown).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vid, self.pid)
    }
}

impl PortKind {
    /// The identity of a USB device, `None` for every other kind of port.
    pub fn identity(&self) -> Option<PortIdentity> {
        match self {
            PortKind::Usb {
                vid,
                pid,
                serial_number,
                ..
            } => Some(PortIdentity {
                vid: *vid,
                pid: *pid,
                serial_number: serial_number.clone(),
            }),
            _ => None,
        }
    }
}

/// The identity of the device currently at `name`, from the system's port list.
pub(crate) fn identity_of(name: &str) -> Option<PortIdentity> {
    list_ports()
        .ok()?
        .into_iter()
        .find(|p| p.name == name)?
        .kind
        .identity()
}

fn describe(name: &str, kind: &PortKind) -> String {
    match kind {
        PortKind::Usb {
            vid,
            pid,
            serial_number,
            manufacturer,
            product,
        } => {
            let mut d = format!("USB {vid:04x}:{pid:04x}");
            for part in [manufacturer, product].into_iter().flatten() {
                let c = clean(part);
                if !c.is_empty() {
                    d.push(' ');
                    d.push_str(&c);
                }
            }
            if let Some(sn) = serial_number {
                let c = clean(sn);
                if !c.is_empty() {
                    d.push_str(&format!(" (serial {c})"));
                }
            }
            d
        }
        PortKind::Pci => format!("built-in serial port {}", clean(name)),
        PortKind::Bluetooth => "Bluetooth serial".to_string(),
        PortKind::Unknown => "serial port".to_string(),
    }
}

fn convert(p: SerialPortInfo) -> PortInfo {
    let kind = match p.port_type {
        SerialPortType::UsbPort(u) => PortKind::Usb {
            vid: u.vid,
            pid: u.pid,
            serial_number: u.serial_number,
            manufacturer: u.manufacturer,
            product: u.product,
        },
        SerialPortType::PciPort => PortKind::Pci,
        SerialPortType::BluetoothPort => PortKind::Bluetooth,
        SerialPortType::Unknown => PortKind::Unknown,
    };
    let description = describe(&p.port_name, &kind);
    PortInfo {
        name: p.port_name,
        kind,
        description,
    }
}

/// List the serial ports the system knows about, sorted by name. The crate's Linux
/// scan without libudev reads `/sys/class/tty` and unwraps its absence, so that is checked here
/// first (the `catch_unwind` below only helps where panics unwind; the release build aborts).
pub fn list_ports() -> std::io::Result<Vec<PortInfo>> {
    #[cfg(target_os = "linux")]
    if !std::path::Path::new("/sys/class/tty").is_dir() {
        return Ok(Vec::new());
    }
    let r = std::panic::catch_unwind(serialport::available_ports)
        .map_err(|_| std::io::Error::other("port enumeration failed"))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut v: Vec<PortInfo> = r.into_iter().map(convert).collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_description_has_ids_and_names() {
        let k = PortKind::Usb {
            vid: 0x0403,
            pid: 0x6001,
            serial_number: Some("A50285BI".into()),
            manufacturer: Some("FTDI".into()),
            product: Some("FT232R USB UART".into()),
        };
        assert_eq!(
            describe("/dev/ttyUSB0", &k),
            "USB 0403:6001 FTDI FT232R USB UART (serial A50285BI)"
        );
    }

    #[test]
    fn device_strings_are_cleaned() {
        let k = PortKind::Usb {
            vid: 1,
            pid: 2,
            serial_number: None,
            manufacturer: Some("Evil\x1b[31m\nCorp".into()),
            product: Some("x".repeat(500)),
        };
        let d = describe("COM1", &k);
        assert!(!d.contains('\x1b') && !d.contains('\n'));
        assert!(d.len() < 200);
    }

    #[test]
    fn bidi_and_zero_width_characters_are_removed_from_descriptions() {
        let k = PortKind::Usb {
            vid: 1,
            pid: 2,
            serial_number: Some("12\u{202e}34\u{200b}".into()),
            manufacturer: Some("Acme\u{202e}Corp".into()),
            product: Some("\u{feff}Dev\u{2066}ice".into()),
        };
        let d = describe("COM1", &k);
        for c in ['\u{202e}', '\u{200b}', '\u{feff}', '\u{2066}'] {
            assert!(!d.contains(c), "U+{:04X} in {d:?}", c as u32);
        }
        assert_eq!(d, "USB 0001:0002 AcmeCorp Device (serial 1234)");
    }

    #[test]
    fn identity_comes_from_usb_ports_only() {
        let k = PortKind::Usb {
            vid: 0x0403,
            pid: 0x6001,
            serial_number: Some("A1".into()),
            manufacturer: None,
            product: None,
        };
        assert_eq!(
            k.identity(),
            Some(PortIdentity {
                vid: 0x0403,
                pid: 0x6001,
                serial_number: Some("A1".into())
            })
        );
        assert_eq!(PortKind::Pci.identity(), None);
        assert_eq!(format!("{}", k.identity().unwrap()), "0403:6001");
    }

    #[test]
    fn enumeration_does_not_panic() {
        let _ = list_ports();
    }
}
