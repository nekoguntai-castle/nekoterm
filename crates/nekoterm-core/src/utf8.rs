//! UTF-8 boundary helper for output framing.
//!
//! The PTY reader may cut a read in the middle of a character. Frames are
//! handed to a terminal emulator that decodes them incrementally, but holding a
//! cut character back for the next frame keeps every frame a self-contained
//! piece of text, which makes the frames easier to log, test and display. The
//! question is answered here: how many bytes at the end of a buffer are the
//! start of a character whose remaining bytes have not arrived yet.
//!
//! The rules come from the syntax of well-formed UTF-8 in RFC 3629, section 4:
//!
//! ```text
//! UTF8-1  = %x00-7F
//! UTF8-2  = %xC2-DF UTF8-tail
//! UTF8-3  = %xE0 %xA0-BF UTF8-tail / %xE1-EC 2( UTF8-tail ) /
//!           %xED %x80-9F UTF8-tail / %xEE-EF 2( UTF8-tail )
//! UTF8-4  = %xF0 %x90-BF 2( UTF8-tail ) / %xF1-F3 3( UTF8-tail ) /
//!           %xF4 %x80-8F 2( UTF8-tail )
//! UTF8-tail = %x80-BF
//! ```
//!
//! # Decisions for input that is not well-formed
//!
//! A tail is reported only when it is a proper prefix of a well-formed
//! sequence, that is, when more bytes can still turn it into a valid character.
//! Anything else will never be completed, so waiting for it would only add
//! latency, and it is reported as 0 (nothing to hold back):
//!
//! * `C0` and `C1` (they could only start an overlong two-byte form), and `F5`
//!   to `FF` (beyond U+10FFFF, or never defined) are never lead bytes.
//! * A second byte outside the range the lead byte allows ends the prospect:
//!   `E0` then below `A0` (overlong), `ED` then `A0` or above (surrogates),
//!   `F0` then below `90` (overlong), `F4` then `90` or above (beyond U+10FFFF).
//! * Continuation bytes with no lead byte before them (a lone `80`-`BF`, or
//!   one that follows ASCII or a complete character) are stray, not a prefix.
//! * A sequence that already has all its bytes is complete, valid or not.
//!
//! Only the last four bytes are inspected, so the cost is constant.

/// Number of trailing bytes of `buf` that form an incomplete but still
/// completable multi-byte UTF-8 sequence (a lead byte plus the continuation
/// bytes seen so far), or 0 when the buffer does not end in one. The result is
/// at most 3.
pub fn incomplete_tail_len(buf: &[u8]) -> usize {
    // The lead byte of a prefix is at most 3 bytes from the end (a 4-byte
    // character missing its last byte has the lead third from the end).
    let window = &buf[buf.len().saturating_sub(3)..];
    let Some(back) = window.iter().rposition(|&b| !is_continuation(b)) else {
        return 0; // only continuation bytes: stray
    };
    let tail = &window[back..];
    let Some(total) = sequence_len(tail[0]) else {
        return 0; // ASCII, or a byte that can never start a character
    };
    if tail.len() >= total {
        return 0; // complete (or over-long, which is not our business)
    }
    match tail.get(1) {
        Some(&second) if !second_byte_ok(tail[0], second) => 0,
        _ => tail.len(),
    }
}

fn is_continuation(b: u8) -> bool {
    b & 0xc0 == 0x80
}

/// Total length of the sequence a lead byte starts, `None` for ASCII and for
/// bytes that are not valid lead bytes.
fn sequence_len(lead: u8) -> Option<usize> {
    match lead {
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

/// Whether `second` may follow `lead` (RFC 3629 restricts it for four leads).
fn second_byte_ok(lead: u8, second: u8) -> bool {
    match lead {
        0xe0 => (0xa0..=0xbf).contains(&second),
        0xed => (0x80..=0x9f).contains(&second),
        0xf0 => (0x90..=0xbf).contains(&second),
        0xf4 => (0x80..=0x8f).contains(&second),
        _ => is_continuation(second),
    }
}

#[cfg(test)]
mod tests {
    use super::incomplete_tail_len as t;

    #[test]
    fn plain_text_and_empty_input_have_no_tail() {
        assert_eq!(t(b""), 0);
        assert_eq!(t(b"abc"), 0);
        assert_eq!(t(b"\x7f"), 0);
    }

    #[test]
    fn documented_cases() {
        let s = "a\u{20ac}".as_bytes(); // 61 e2 82 ac
        assert_eq!(t(s), 0);
        assert_eq!(t(&s[..2]), 1);
        assert_eq!(t(&s[..3]), 2);
        assert_eq!(t(&[0x82, 0xac]), 0);
        assert_eq!(t(&[b'a', 0x82]), 0);
        assert_eq!(t(&[0xf0, 0x9f, 0x98]), 3);
        assert_eq!(t(&[0xf0, 0x9f, 0x98, 0x80]), 0);
        assert_eq!(t(&[0xc3]), 1);
    }

    /// Every character length, cut at every point: the held-back length is the
    /// number of bytes present, until the character is whole.
    #[test]
    fn every_truncation_point_of_two_three_and_four_byte_sequences() {
        let samples = [
            "\u{80}",
            "\u{e9}",
            "\u{7ff}", // 2 bytes: first, middle, last of the range
            "\u{800}",
            "\u{20ac}",
            "\u{d7ff}",
            "\u{e000}",
            "\u{ffff}", // 3 bytes, around the surrogate gap
            "\u{10000}",
            "\u{1f600}",
            "\u{10ffff}", // 4 bytes
        ];
        for ch in samples {
            let bytes = ch.as_bytes();
            for prefix in ["", "x", "\u{3053}"] {
                for cut in 0..=bytes.len() {
                    let mut buf = prefix.as_bytes().to_vec();
                    buf.extend_from_slice(&bytes[..cut]);
                    let expect = if cut == bytes.len() { 0 } else { cut };
                    assert_eq!(
                        t(&buf),
                        expect,
                        "{ch:?} cut after {cut} byte(s), prefix {prefix:?}"
                    );
                }
            }
        }
    }

    /// Exhaustive over the first byte of a sequence: only the valid leads are held.
    #[test]
    fn single_lead_byte_classes() {
        for b in 0x00..=0xffu8 {
            let expect = usize::from((0xc2..=0xf4).contains(&b));
            assert_eq!(t(&[b]), expect, "lone byte {b:#04x}");
        }
    }

    /// Exhaustive over the second byte: the ranges of RFC 3629 decide.
    #[test]
    fn second_byte_ranges() {
        for lead in 0xc2..=0xf4u8 {
            for second in 0x00..=0xffu8 {
                let ok = match lead {
                    0xe0 => (0xa0..=0xbf).contains(&second),
                    0xed => (0x80..=0x9f).contains(&second),
                    0xf0 => (0x90..=0xbf).contains(&second),
                    0xf4 => (0x80..=0x8f).contains(&second),
                    _ => (0x80..=0xbf).contains(&second),
                };
                let total = if lead < 0xe0 {
                    2
                } else if lead < 0xf0 {
                    3
                } else {
                    4
                };
                // A rejected second byte abandons the lead; the second byte then stands
                // alone, and is itself held only when it is a valid lead byte.
                let expect = if ok {
                    if total > 2 { 2 } else { 0 }
                } else {
                    usize::from((0xc2..=0xf4).contains(&second))
                };
                assert_eq!(t(&[lead, second]), expect, "{lead:#04x} {second:#04x}");
            }
        }
    }

    #[test]
    fn overlong_and_out_of_range_forms_are_not_held() {
        assert_eq!(t(&[0xc0]), 0);
        assert_eq!(t(&[0xc1]), 0);
        assert_eq!(t(&[0xc0, 0x80]), 0);
        assert_eq!(t(&[0xe0, 0x80]), 0); // overlong three-byte
        assert_eq!(t(&[0xe0, 0x9f]), 0);
        assert_eq!(t(&[0xe0, 0xa0]), 2);
        assert_eq!(t(&[0xed, 0xa0]), 0); // surrogate range
        assert_eq!(t(&[0xed, 0x9f]), 2);
        assert_eq!(t(&[0xf0, 0x80]), 0); // overlong four-byte
        assert_eq!(t(&[0xf0, 0x8f, 0x80]), 0);
        assert_eq!(t(&[0xf0, 0x90, 0x80]), 3);
        assert_eq!(t(&[0xf4, 0x90]), 0); // beyond U+10FFFF
        assert_eq!(t(&[0xf4, 0x8f, 0xbf]), 3);
        for b in 0xf5..=0xffu8 {
            assert_eq!(t(&[b]), 0);
            assert_eq!(t(&[b, 0x80, 0x80]), 0);
        }
    }

    #[test]
    fn stray_and_surplus_continuation_bytes_are_not_held() {
        assert_eq!(t(&[0x80]), 0);
        assert_eq!(t(&[0x80, 0x80, 0x80, 0x80]), 0);
        assert_eq!(t(&[b'a', 0x80, 0x80]), 0);
        // A complete character followed by a stray continuation byte.
        assert_eq!(t(&[0xc3, 0xa9, 0xa9]), 0);
        assert_eq!(t(&[0xe2, 0x82, 0xac, 0x82]), 0);
        // A lead too far back to still be waiting: four bytes after a three-byte lead.
        assert_eq!(t(&[0xe2, 0x82, 0x82, 0x82]), 0);
        // A lead followed by an ASCII byte was abandoned by the sender.
        assert_eq!(t(&[0xe2, b'a']), 0);
        assert_eq!(t(&[0xf0, 0x9f, b'a']), 0);
    }

    #[test]
    fn only_the_end_of_the_buffer_matters() {
        assert_eq!(t(b"\xe3\x81\x93\xe3\x81"), 2);
        assert_eq!(t(b"\xff\xfe\xe3"), 1);
        assert_eq!(t(&[0xf0, 0x9f, 0x98, 0x80, 0xf0]), 1);
        let mut long = vec![b'a'; 100_000];
        long.extend_from_slice(&[0xf0, 0x9f]);
        assert_eq!(t(&long), 2);
    }

    /// Cross-check against the standard library's decoder over many short buffers
    /// built from a mix of interesting bytes: a held tail must be exactly what
    /// `from_utf8` reports as an unexpected end of input.
    #[test]
    fn agrees_with_the_standard_decoder_on_truncated_input() {
        let alphabet = [
            0x00u8, b'a', 0x7f, 0x80, 0x8f, 0x90, 0x9f, 0xa0, 0xbf, 0xc0, 0xc2, 0xdf, 0xe0, 0xe1,
            0xed, 0xef, 0xf0, 0xf4, 0xf5, 0xff,
        ];
        let mut buf = [0u8; 4];
        let n = alphabet.len();
        for len in 0..=4usize {
            for mut code in 0..n.pow(len as u32) {
                for slot in buf.iter_mut().take(len) {
                    *slot = alphabet[code % n];
                    code /= n;
                }
                let b = &buf[..len];
                let held = t(b);
                // The stdlib view: scan, skipping invalid bytes, and note whether
                // the final error is "ran out of input" (error_len() == None).
                let mut rest = b;
                let mut incomplete = 0;
                loop {
                    match std::str::from_utf8(rest) {
                        Ok(_) => break,
                        Err(e) => {
                            let valid = e.valid_up_to();
                            match e.error_len() {
                                Some(skip) => rest = &rest[valid + skip..],
                                None => {
                                    incomplete = rest.len() - valid;
                                    break;
                                }
                            }
                        }
                    }
                }
                assert_eq!(held, incomplete, "bytes {b:02x?}");
            }
        }
    }
}

/// Kani proofs (`cargo kani -p nekoterm-core`, nightly CI job `kani`; see specs/README.md).
#[cfg(kani)]
mod proofs {
    use super::*;

    /// For every buffer of up to 6 bytes: the held tail never exceeds 3 bytes or the buffer (so
    /// `pty/coalesce.rs` `flush` computing `pending.len() - hold` cannot underflow), and a
    /// non-zero tail is a lead byte followed only by continuation bytes, still short of its length.
    #[kani::proof]
    #[kani::unwind(8)]
    fn incomplete_tail_len_is_bounded_and_a_real_prefix() {
        let raw: [u8; 6] = kani::any();
        let n: usize = kani::any();
        kani::assume(n <= 6);
        let buf = &raw[..n];
        let t = incomplete_tail_len(buf);
        assert!(t <= 3);
        assert!(t <= n);
        if t > 0 {
            let tail = &buf[n - t..];
            let total = sequence_len(tail[0]);
            assert!(total.is_some());
            assert!(t < total.unwrap_or(0));
            assert!(tail[1..].iter().all(|&b| is_continuation(b)));
        }
    }
}
