//! The protobuf reader and writer of both protocols: only what their messages use.
//!
//! The reader never allocates and never goes into a nested message by itself: a caller that knows a field is a message
//! reads its bytes with another [`Reader`], so nesting is never deeper than the schema the caller follows. A field the
//! caller does not know is skipped. Anything malformed ends the reading with [`Malformed`].

#![allow(dead_code)] // until both engines are built

/// The bytes are not a protobuf message, or a field has the wrong type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Malformed;

/// The largest field number protobuf allows.
const MAX_FIELD: u64 = (1 << 29) - 1;

/// The value of one field, by wire type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

impl<'a> Value<'a> {
    /// A `uint64`, `uint32`, `int32`, `bool` or enum field.
    pub fn uint(self) -> Result<u64, Malformed> {
        match self {
            Value::Varint(v) => Ok(v),
            _ => Err(Malformed),
        }
    }

    /// A `bytes`, `string` or message field.
    pub fn bytes(self) -> Result<&'a [u8], Malformed> {
        match self {
            Value::Bytes(b) => Ok(b),
            _ => Err(Malformed),
        }
    }
}

/// The fields of one message, in the order they are written. Yields nothing more after an error.
#[derive(Clone)]
pub(crate) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(message: &'a [u8]) -> Self {
        Reader { rest: message }
    }

    fn varint(&mut self) -> Result<u64, Malformed> {
        let mut v = 0u64;
        for i in 0..10 {
            let (&b, rest) = self.rest.split_first().ok_or(Malformed)?;
            self.rest = rest;
            // The tenth byte holds the top bit of a u64 and nothing else.
            if i == 9 && b > 1 {
                return Err(Malformed);
            }
            v |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(Malformed)
    }

    fn take(&mut self, n: u64) -> Result<&'a [u8], Malformed> {
        let n = usize::try_from(n).map_err(|_| Malformed)?;
        let (head, rest) = self.rest.split_at_checked(n).ok_or(Malformed)?;
        self.rest = rest;
        Ok(head)
    }

    fn field(&mut self) -> Result<(u32, Value<'a>), Malformed> {
        let key = self.varint()?;
        let field = key >> 3;
        if field == 0 || field > MAX_FIELD {
            return Err(Malformed);
        }
        let value = match key & 7 {
            0 => Value::Varint(self.varint()?),
            1 => {
                let b = self.take(8)?;
                Value::Fixed64(u64::from_le_bytes(b.try_into().map_err(|_| Malformed)?))
            }
            2 => {
                let n = self.varint()?;
                Value::Bytes(self.take(n)?)
            }
            5 => {
                let b = self.take(4)?;
                Value::Fixed32(u32::from_le_bytes(b.try_into().map_err(|_| Malformed)?))
            }
            // Groups (3 and 4) are in none of the messages; 6 and 7 do not exist.
            _ => return Err(Malformed),
        };
        Ok((field as u32, value))
    }
}

impl<'a> Iterator for Reader<'a> {
    type Item = Result<(u32, Value<'a>), Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let r = self.field();
        if r.is_err() {
            self.rest = &[];
        }
        Some(r)
    }
}

/// A message being written. The caller chooses the field numbers; nested messages are written first.
#[derive(Default)]
pub(crate) struct Writer {
    out: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Writer::default()
    }

    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.out.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.out.push(v as u8);
    }

    pub fn uint(&mut self, field: u32, v: u64) -> &mut Self {
        self.varint(u64::from(field) << 3);
        self.varint(v);
        self
    }

    /// A `bytes`, `string` or message field.
    pub fn bytes(&mut self, field: u32, v: &[u8]) -> &mut Self {
        self.varint(u64::from(field) << 3 | 2);
        self.varint(v.len() as u64);
        self.out.extend_from_slice(v);
        self
    }

    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(b: &[u8]) -> Result<Vec<(u32, Value<'_>)>, Malformed> {
        Reader::new(b).collect()
    }

    #[test]
    fn what_is_written_is_read_back() {
        let inner = Writer::new().uint(1, 300).finish();
        let m = Writer::new()
            .uint(1, 0)
            .uint(3, u64::MAX)
            .bytes(6, b"diff")
            .bytes(2, &inner)
            .uint(MAX_FIELD as u32, 127)
            .bytes(7, b"")
            .finish();
        let got = all(&m).unwrap();
        assert_eq!(
            got,
            [
                (1, Value::Varint(0)),
                (3, Value::Varint(u64::MAX)),
                (6, Value::Bytes(b"diff")),
                (2, Value::Bytes(&inner)),
                (MAX_FIELD as u32, Value::Varint(127)),
                (7, Value::Bytes(b"")),
            ]
        );
        assert_eq!(
            all(got[3].1.bytes().unwrap()).unwrap(),
            [(1, Value::Varint(300))]
        );
    }

    #[test]
    fn known_bytes() {
        assert_eq!(Writer::new().uint(1, 150).finish(), [0x08, 0x96, 0x01]);
        assert_eq!(
            Writer::new().bytes(2, b"hi").finish(),
            [0x12, 2, b'h', b'i']
        );
    }

    #[test]
    fn fixed_fields_are_read_so_that_they_can_be_skipped() {
        let mut m = vec![0x09, 1, 0, 0, 0, 0, 0, 0, 0, 0x15, 2, 0, 0, 0];
        m.extend(Writer::new().uint(3, 4).finish());
        assert_eq!(
            all(&m).unwrap(),
            [
                (1, Value::Fixed64(1)),
                (2, Value::Fixed32(2)),
                (3, Value::Varint(4))
            ]
        );
    }

    #[test]
    fn malformed_input_is_refused() {
        let cases: &[&[u8]] = &[
            &[0x08],                // no value
            &[0x80],                // unfinished key
            &[0x00, 1],             // field 0
            &[0x0b],                // start of a group
            &[0x0c],                // end of a group
            &[0x0e, 0],             // wire type 6
            &[0x0f, 0],             // wire type 7
            &[0x12, 3, b'a', b'b'], // length beyond the end
            &[0x09, 1, 2, 3],       // short fixed64
            &[0x0d, 1, 2, 3],       // short fixed32
            // a length of u64::MAX
            &[
                0x12, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
            ],
            // an eleven byte varint
            &[
                0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0,
            ],
            // bits above 64
            &[
                0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2,
            ],
            // field number above the limit (1 << 29)
            &[0x80, 0x80, 0x80, 0x80, 0x10, 0],
        ];
        for c in cases {
            assert_eq!(all(c), Err(Malformed), "{c:02x?}");
        }
    }

    #[test]
    fn nothing_follows_an_error_and_types_are_checked() {
        let mut r = Reader::new(&[0x0b, 0x08, 1]);
        assert_eq!(r.next(), Some(Err(Malformed)));
        assert_eq!(r.next(), None);
        assert_eq!(Value::Varint(1).bytes(), Err(Malformed));
        assert_eq!(Value::Bytes(b"x").uint(), Err(Malformed));
        assert_eq!(Value::Fixed32(1).uint(), Err(Malformed));
    }

    #[test]
    fn any_bytes_end() {
        // A small generator instead of a fixed list: the reader must return, and never read past the end.
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..20_000 {
            let mut buf = Vec::new();
            for _ in 0..(x % 40) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                buf.push(x as u8);
            }
            x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            assert!(Reader::new(&buf).count() <= buf.len());
        }
    }
}
