//! The simplest [`RemoteScreen`]: it holds the newest state only, drops a difference from any other, and hands the
//! server's own screen changes on as they are. Correct but slower than keeping states (the server often builds on an
//! older one), and what it writes has not been read by us first: for tests, and for nothing a user sees.

use super::RemoteScreen;
use crate::resilient::pb::{Malformed, Reader};
use bytes::Bytes;

/// Output that may wait to be taken. Past it no further state is applied.
const MAX_WAITING: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Latest {
    newest: u64,
    echo_ack: u64,
    waiting: Vec<u8>,
}

/// The output bytes of a server's `diff`, and its echo acknowledgement.
fn read(diff: &[u8]) -> Result<(Vec<u8>, Option<u64>), Malformed> {
    let (mut output, mut echo) = (Vec::new(), None);
    for field in Reader::new(diff) {
        let (number, instruction) = field?;
        if number != 1 {
            continue;
        }
        for field in Reader::new(instruction.bytes()?) {
            let (number, value) = field?;
            for inner in Reader::new(value.bytes()?) {
                match (number, inner?) {
                    (2, (4, bytes)) => output.extend_from_slice(bytes.bytes()?),
                    (7, (8, n)) => echo = Some(n.uint()?),
                    // 3 is the screen size, which the bytes that follow are drawn for.
                    _ => {}
                }
            }
        }
    }
    Ok((output, echo))
}

impl RemoteScreen for Latest {
    fn apply(&mut self, old: u64, new: u64, diff: &[u8]) -> bool {
        if new <= self.newest {
            return true;
        }
        if old != self.newest || self.waiting.len() > MAX_WAITING {
            return false;
        }
        let Ok((output, echo)) = read(diff) else {
            return false;
        };
        self.waiting.extend(output);
        self.echo_ack = echo.unwrap_or(self.echo_ack);
        self.newest = new;
        true
    }

    fn throwaway(&mut self, _below: u64) {}

    fn newest(&self) -> u64 {
        self.newest
    }

    fn echo_ack(&self) -> u64 {
        self.echo_ack
    }

    fn take_output(&mut self) -> Option<Bytes> {
        (!self.waiting.is_empty()).then(|| std::mem::take(&mut self.waiting).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resilient::pb::Writer;

    fn diff(field: u32, inner: u32, bytes: &[u8]) -> Vec<u8> {
        let inner = Writer::new().bytes(inner, bytes).finish();
        let instruction = Writer::new().bytes(field, &inner).finish();
        Writer::new().bytes(1, &instruction).finish()
    }

    #[test]
    fn only_a_difference_from_the_newest_state_is_taken() {
        let mut s = Latest::default();
        assert!(s.apply(0, 2, &diff(2, 4, b"ab")));
        assert!(!s.apply(0, 3, &diff(2, 4, b"no")), "an older base");
        assert!(s.apply(0, 2, &diff(2, 4, b"again")), "held already");
        assert!(!s.apply(2, 4, &[0x0b]), "malformed");
        assert!(s.apply(2, 4, &diff(2, 4, b"c")));
        assert_eq!(s.newest(), 4);
        assert_eq!(s.take_output().as_deref(), Some(&b"abc"[..]));
        assert_eq!(s.take_output(), None);
        let echo = Writer::new().uint(8, 17).finish();
        let echo = Writer::new().bytes(7, &echo).finish();
        assert!(s.apply(4, 5, &Writer::new().bytes(1, &echo).finish()));
        assert_eq!(s.echo_ack(), 17);
    }
}
