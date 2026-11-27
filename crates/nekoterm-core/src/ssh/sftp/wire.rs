//! SFTP protocol version 3 on the wire: packet types, attributes, and bounds-checked
//! readers. Pure functions on byte slices; nothing here touches a socket.
//!
//! Every length field is hostile: a reader never allocates from a length it has not first
//! checked against the bytes that are actually there.

use bytes::Bytes;

pub(crate) const FXP_INIT: u8 = 1;
pub(crate) const FXP_VERSION: u8 = 2;
pub(crate) const FXP_OPEN: u8 = 3;
pub(crate) const FXP_CLOSE: u8 = 4;
pub(crate) const FXP_READ: u8 = 5;
pub(crate) const FXP_WRITE: u8 = 6;
pub(crate) const FXP_LSTAT: u8 = 7;
pub(crate) const FXP_FSTAT: u8 = 8;
pub(crate) const FXP_SETSTAT: u8 = 9;
pub(crate) const FXP_FSETSTAT: u8 = 10;
pub(crate) const FXP_OPENDIR: u8 = 11;
pub(crate) const FXP_READDIR: u8 = 12;
pub(crate) const FXP_REMOVE: u8 = 13;
pub(crate) const FXP_MKDIR: u8 = 14;
pub(crate) const FXP_RMDIR: u8 = 15;
pub(crate) const FXP_REALPATH: u8 = 16;
pub(crate) const FXP_STAT: u8 = 17;
pub(crate) const FXP_RENAME: u8 = 18;
pub(crate) const FXP_READLINK: u8 = 19;
pub(crate) const FXP_SYMLINK: u8 = 20;
pub(crate) const FXP_STATUS: u8 = 101;
pub(crate) const FXP_HANDLE: u8 = 102;
pub(crate) const FXP_DATA: u8 = 103;
pub(crate) const FXP_NAME: u8 = 104;
pub(crate) const FXP_ATTRS: u8 = 105;
pub(crate) const FXP_EXTENDED: u8 = 200;
pub(crate) const FXP_EXTENDED_REPLY: u8 = 201;

pub(crate) const ATTR_SIZE: u32 = 0x1;
pub(crate) const ATTR_UIDGID: u32 = 0x2;
pub(crate) const ATTR_PERMISSIONS: u32 = 0x4;
pub(crate) const ATTR_ACMODTIME: u32 = 0x8;
pub(crate) const ATTR_EXTENDED: u32 = 0x8000_0000;

/// Largest handle we accept from a server (the draft says 256).
pub(crate) const MAX_HANDLE: usize = 256;
/// Extended attribute pairs / extension pairs we are willing to skip over in one structure.
pub(crate) const MAX_EXT_PAIRS: u32 = 256;

/// Open flags of `SSH_FXP_OPEN` (`pflags`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    pub const READ: OpenFlags = OpenFlags(0x01);
    pub const WRITE: OpenFlags = OpenFlags(0x02);
    pub const APPEND: OpenFlags = OpenFlags(0x04);
    pub const CREATE: OpenFlags = OpenFlags(0x08);
    pub const TRUNCATE: OpenFlags = OpenFlags(0x10);
    pub const EXCLUSIVE: OpenFlags = OpenFlags(0x20);
    pub const fn or(self, o: OpenFlags) -> OpenFlags {
        OpenFlags(self.0 | o.0)
    }
}

/// An SFTP status code (`SSH_FX_*`), as the server sent it. Unknown values are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusCode(pub u32);

impl StatusCode {
    pub const OK: StatusCode = StatusCode(0);
    pub const EOF: StatusCode = StatusCode(1);
    pub const NO_SUCH_FILE: StatusCode = StatusCode(2);
    pub const PERMISSION_DENIED: StatusCode = StatusCode(3);
    pub const FAILURE: StatusCode = StatusCode(4);
    pub const BAD_MESSAGE: StatusCode = StatusCode(5);
    pub const NO_CONNECTION: StatusCode = StatusCode(6);
    pub const CONNECTION_LOST: StatusCode = StatusCode(7);
    pub const OP_UNSUPPORTED: StatusCode = StatusCode(8);

    pub fn name(self) -> &'static str {
        match self.0 {
            0 => "ok",
            1 => "end of file",
            2 => "no such file",
            3 => "permission denied",
            4 => "failure",
            5 => "bad message",
            6 => "no connection",
            7 => "connection lost",
            8 => "operation unsupported",
            _ => "unknown status",
        }
    }
}

/// The kind of object, from the `S_IFMT` bits of the permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    File,
    Dir,
    Symlink,
    /// Device, socket, fifo.
    Other,
    /// The server sent no permissions.
    Unknown,
}

/// File attributes (protocol v3). Every field is optional because servers omit them.
/// Times are seconds since the Unix epoch (a v3 limitation: 32 bit, no sub-second part).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attrs {
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub permissions: Option<u32>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
}

impl Attrs {
    pub fn file_type(&self) -> FileType {
        match self.permissions.map(|p| p & 0o170_000) {
            Some(0o100_000) => FileType::File,
            Some(0o040_000) => FileType::Dir,
            Some(0o120_000) => FileType::Symlink,
            Some(_) => FileType::Other,
            None => FileType::Unknown,
        }
    }
    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Dir
    }
    pub fn is_file(&self) -> bool {
        self.file_type() == FileType::File
    }
    pub fn is_symlink(&self) -> bool {
        self.file_type() == FileType::Symlink
    }
    /// The permission bits only (`0o7777`), without the file type.
    pub fn mode(&self) -> Option<u32> {
        self.permissions.map(|p| p & 0o7777)
    }
}

/// A short read of a packet: the message says what was missing. Never carries server text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WireError(pub &'static str);

/// Bounds-checked reader over one packet.
pub(crate) struct Rd<'a> {
    b: &'a [u8],
    pub pos: usize,
}

impl<'a> Rd<'a> {
    pub fn new(b: &'a [u8]) -> Rd<'a> {
        Rd { b, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.b.len() - self.pos
    }
    pub fn u8(&mut self) -> Result<u8, WireError> {
        let v = *self.b.get(self.pos).ok_or(WireError("truncated packet"))?;
        self.pos += 1;
        Ok(v)
    }
    pub fn u32(&mut self) -> Result<u32, WireError> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    pub fn u64(&mut self) -> Result<u64, WireError> {
        let s = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        Ok(u64::from_be_bytes(a))
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        if n > self.remaining() {
            return Err(WireError("length field larger than the packet"));
        }
        let s = &self.b[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    /// A length-prefixed string; the length is checked against what is left.
    pub fn string(&mut self) -> Result<&'a [u8], WireError> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    pub fn attrs(&mut self) -> Result<Attrs, WireError> {
        let flags = self.u32()?;
        let mut a = Attrs::default();
        if flags & ATTR_SIZE != 0 {
            a.size = Some(self.u64()?);
        }
        if flags & ATTR_UIDGID != 0 {
            a.uid = Some(self.u32()?);
            a.gid = Some(self.u32()?);
        }
        if flags & ATTR_PERMISSIONS != 0 {
            a.permissions = Some(self.u32()?);
        }
        if flags & ATTR_ACMODTIME != 0 {
            a.atime = Some(self.u32()?);
            a.mtime = Some(self.u32()?);
        }
        if flags & ATTR_EXTENDED != 0 {
            let n = self.u32()?;
            if n > MAX_EXT_PAIRS {
                return Err(WireError("too many extended attributes"));
            }
            for _ in 0..n {
                self.string()?;
                self.string()?;
            }
        }
        Ok(a)
    }
}

/// Packet builder. The 4 byte length prefix is filled in by [`Wr::finish`].
pub(crate) struct Wr {
    b: Vec<u8>,
}

impl Wr {
    pub fn new(ty: u8, capacity: usize) -> Wr {
        let mut b = Vec::with_capacity(capacity + 16);
        b.extend_from_slice(&[0, 0, 0, 0, ty]);
        Wr { b }
    }
    pub fn u32(&mut self, v: u32) -> &mut Wr {
        self.b.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Wr {
        self.b.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn string(&mut self, s: &[u8]) -> &mut Wr {
        self.u32(u32::try_from(s.len()).unwrap_or(u32::MAX));
        self.b.extend_from_slice(s);
        self
    }
    pub fn attrs(&mut self, a: &Attrs) -> &mut Wr {
        let mut flags = 0;
        if a.size.is_some() {
            flags |= ATTR_SIZE;
        }
        if a.uid.is_some() && a.gid.is_some() {
            flags |= ATTR_UIDGID;
        }
        if a.permissions.is_some() {
            flags |= ATTR_PERMISSIONS;
        }
        if a.atime.is_some() && a.mtime.is_some() {
            flags |= ATTR_ACMODTIME;
        }
        self.u32(flags);
        if let Some(s) = a.size {
            self.u64(s);
        }
        if let (Some(u), Some(g)) = (a.uid, a.gid) {
            self.u32(u).u32(g);
        }
        if let Some(p) = a.permissions {
            self.u32(p);
        }
        if let (Some(at), Some(mt)) = (a.atime, a.mtime) {
            self.u32(at).u32(mt);
        }
        self
    }
    pub fn finish(mut self) -> Vec<u8> {
        let len = u32::try_from(self.b.len() - 4).unwrap_or(u32::MAX);
        self.b[..4].copy_from_slice(&len.to_be_bytes());
        self.b
    }
}

/// One entry of an `SSH_FXP_NAME` reply. `name` is raw bytes: SFTP names are not
/// guaranteed to be UTF-8, and they are never trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawName {
    pub name: Vec<u8>,
    pub attrs: Attrs,
}

/// A parsed reply, still untrusted.
#[derive(Debug)]
pub(crate) enum Reply {
    Status { code: StatusCode, message: Vec<u8> },
    Handle(Vec<u8>),
    Data(Bytes),
    Name(Vec<RawName>),
    Attrs(Attrs),
    Extended(Bytes),
}

impl Reply {
    pub fn kind(&self) -> &'static str {
        match self {
            Reply::Status { .. } => "STATUS",
            Reply::Handle(_) => "HANDLE",
            Reply::Data(_) => "DATA",
            Reply::Name(_) => "NAME",
            Reply::Attrs(_) => "ATTRS",
            Reply::Extended(_) => "EXTENDED_REPLY",
        }
    }
}

/// Parse a reply frame (the payload after the length prefix): `(request id, reply)`.
pub(crate) fn parse_reply(frame: Bytes) -> Result<(u32, Reply), WireError> {
    let mut r = Rd::new(&frame);
    let ty = r.u8()?;
    let id = r.u32()?;
    let reply = match ty {
        FXP_STATUS => {
            let code = StatusCode(r.u32()?);
            // Older servers omit message and language tag; be lenient there only.
            let message = if r.remaining() >= 4 {
                r.string()?.to_vec()
            } else {
                Vec::new()
            };
            Reply::Status { code, message }
        }
        FXP_HANDLE => {
            let h = r.string()?;
            if h.is_empty() || h.len() > MAX_HANDLE {
                return Err(WireError("handle of unreasonable size"));
            }
            Reply::Handle(h.to_vec())
        }
        FXP_DATA => {
            let n = r.u32()? as usize;
            let start = r.pos;
            r.take(n)?;
            Reply::Data(frame.slice(start..start + n))
        }
        FXP_NAME => {
            let count = r.u32()? as usize;
            // Each entry is at least 4+4+4 bytes (two empty strings and empty attrs).
            if count > r.remaining() / 12 {
                return Err(WireError("name count larger than the packet"));
            }
            let mut v = Vec::with_capacity(count);
            for _ in 0..count {
                let name = r.string()?.to_vec();
                let _longname = r.string()?;
                let attrs = r.attrs()?;
                v.push(RawName { name, attrs });
            }
            Reply::Name(v)
        }
        FXP_ATTRS => Reply::Attrs(r.attrs()?),
        FXP_EXTENDED_REPLY => {
            let start = r.pos;
            Reply::Extended(frame.slice(start..))
        }
        _ => return Err(WireError("unexpected packet type")),
    };
    Ok((id, reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs_full() -> Attrs {
        Attrs {
            size: Some(1 << 40),
            uid: Some(1),
            gid: Some(2),
            permissions: Some(0o100_644),
            atime: Some(5),
            mtime: Some(6),
        }
    }

    #[test]
    fn attrs_round_trip() {
        let a = attrs_full();
        let mut w = Wr::new(FXP_ATTRS, 0);
        w.u32(7).attrs(&a);
        let p = w.finish();
        let (id, r) = parse_reply(Bytes::from(p[4..].to_vec())).unwrap();
        assert_eq!(id, 7);
        match r {
            Reply::Attrs(b) => assert_eq!(b, a),
            _ => panic!("kind"),
        }
        assert!(a.is_file() && !a.is_dir());
        assert_eq!(a.mode(), Some(0o644));
    }

    #[test]
    fn hostile_lengths_are_rejected_not_allocated() {
        // String claims 4 GiB.
        let mut p = vec![FXP_HANDLE, 0, 0, 0, 1];
        p.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_reply(Bytes::from(p)).is_err());
        // NAME with a count of 4 billion and no entries.
        let mut p = vec![FXP_NAME, 0, 0, 0, 1];
        p.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(parse_reply(Bytes::from(p)).is_err());
        // DATA longer than the packet.
        let mut p = vec![FXP_DATA, 0, 0, 0, 1];
        p.extend_from_slice(&10u32.to_be_bytes());
        p.extend_from_slice(b"abc");
        assert!(parse_reply(Bytes::from(p)).is_err());
        // Empty / huge handle.
        let mut p = vec![FXP_HANDLE, 0, 0, 0, 1, 0, 0, 0, 0];
        assert!(parse_reply(Bytes::from(p.clone())).is_err());
        p.truncate(5);
        p.extend_from_slice(&300u32.to_be_bytes());
        p.extend_from_slice(&[1u8; 300]);
        assert!(parse_reply(Bytes::from(p)).is_err());
        // Too many extended attrs.
        let mut p = vec![FXP_ATTRS, 0, 0, 0, 1];
        p.extend_from_slice(&ATTR_EXTENDED.to_be_bytes());
        p.extend_from_slice(&1_000_000u32.to_be_bytes());
        assert!(parse_reply(Bytes::from(p)).is_err());
        // Unknown type, empty packet.
        assert!(parse_reply(Bytes::from_static(&[77, 0, 0, 0, 1])).is_err());
        assert!(parse_reply(Bytes::new()).is_err());
    }

    #[test]
    fn status_without_message_is_accepted() {
        let p = vec![FXP_STATUS, 0, 0, 0, 9, 0, 0, 0, 2];
        match parse_reply(Bytes::from(p)).unwrap().1 {
            Reply::Status { code, message } => {
                assert_eq!(code, StatusCode::NO_SUCH_FILE);
                assert!(message.is_empty());
            }
            _ => panic!(),
        }
    }

    #[test]
    fn data_is_a_slice_of_the_frame() {
        let mut p = vec![FXP_DATA, 0, 0, 0, 3, 0, 0, 0, 5];
        p.extend_from_slice(b"hello");
        match parse_reply(Bytes::from(p)).unwrap().1 {
            Reply::Data(d) => assert_eq!(&d[..], b"hello"),
            _ => panic!(),
        }
    }

    #[test]
    fn file_types() {
        let t = |p| {
            Attrs {
                permissions: Some(p),
                ..Attrs::default()
            }
            .file_type()
        };
        assert_eq!(t(0o040_755), FileType::Dir);
        assert_eq!(t(0o120_777), FileType::Symlink);
        assert_eq!(t(0o020_600), FileType::Other);
        assert_eq!(Attrs::default().file_type(), FileType::Unknown);
    }
}
