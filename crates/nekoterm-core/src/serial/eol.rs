//! Line-ending translation for serial links, stateful so a CR LF split across reads is not
//! doubled.

/// What to do with line endings. Used for received data (device to terminal: usually
/// `LfToCrLf` or `AnyToCrLf`) and for transmitted data (terminal to device: the terminal sends
/// CR for Enter; `CrToCrLf` or `CrToLf` for devices that want more).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Eol {
    /// Bytes unchanged.
    #[default]
    Keep,
    /// A bare LF becomes CR LF.
    LfToCrLf,
    /// A bare CR becomes CR LF.
    CrToCrLf,
    /// CR, LF and CR LF each become CR LF.
    AnyToCrLf,
    /// CR becomes LF (a following LF is absorbed).
    CrToLf,
}

#[derive(Debug, Clone, Default)]
pub struct Translator {
    mode: Eol,
    /// The previous byte was a CR that we already expanded or converted: a directly following LF is absorbed.
    skip_lf: bool,
    /// The previous byte was a CR (for `LfToCrLf`).
    prev_cr: bool,
}

impl Translator {
    pub fn new(mode: Eol) -> Translator {
        Translator {
            mode,
            skip_lf: false,
            prev_cr: false,
        }
    }

    pub fn is_keep(&self) -> bool {
        self.mode == Eol::Keep
    }

    /// Translate `input`, appending to `out`.
    pub fn apply(&mut self, input: &[u8], out: &mut Vec<u8>) {
        if self.mode == Eol::Keep {
            out.extend_from_slice(input);
            return;
        }
        out.reserve(input.len() + input.len() / 8);
        for &b in input {
            match (self.mode, b) {
                (Eol::LfToCrLf, b'\n') => {
                    if !self.prev_cr {
                        out.push(b'\r');
                    }
                    out.push(b'\n');
                }
                (Eol::CrToCrLf | Eol::AnyToCrLf, b'\r') => {
                    out.extend_from_slice(b"\r\n");
                    self.skip_lf = true;
                    continue;
                }
                (Eol::AnyToCrLf, b'\n') => {
                    if !self.skip_lf {
                        out.extend_from_slice(b"\r\n");
                    }
                }
                (Eol::CrToCrLf, b'\n') => {
                    if !self.skip_lf {
                        out.push(b'\n');
                    }
                }
                (Eol::CrToLf, b'\r') => {
                    out.push(b'\n');
                    self.skip_lf = true;
                    continue;
                }
                (Eol::CrToLf, b'\n') => {
                    if !self.skip_lf {
                        out.push(b'\n');
                    }
                }
                _ => out.push(b),
            }
            self.skip_lf = false;
            self.prev_cr = b == b'\r';
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mode: Eol, chunks: &[&[u8]]) -> Vec<u8> {
        let mut t = Translator::new(mode);
        let mut out = Vec::new();
        for c in chunks {
            t.apply(c, &mut out);
        }
        out
    }

    #[test]
    fn modes() {
        assert_eq!(run(Eol::Keep, &[b"a\r\nb\nc\r"]), b"a\r\nb\nc\r");
        assert_eq!(run(Eol::LfToCrLf, &[b"a\nb\r\nc"]), b"a\r\nb\r\nc");
        assert_eq!(run(Eol::CrToCrLf, &[b"a\rb\r\nc\n"]), b"a\r\nb\r\nc\n");
        assert_eq!(run(Eol::AnyToCrLf, &[b"a\rb\nc\r\nd"]), b"a\r\nb\r\nc\r\nd");
        assert_eq!(run(Eol::CrToLf, &[b"a\rb\r\nc\n"]), b"a\nb\nc\n");
    }

    #[test]
    fn a_crlf_split_across_chunks_is_not_doubled() {
        assert_eq!(run(Eol::LfToCrLf, &[b"a\r", b"\nb"]), b"a\r\nb");
        assert_eq!(run(Eol::CrToCrLf, &[b"a\r", b"\nb"]), b"a\r\nb");
        assert_eq!(run(Eol::AnyToCrLf, &[b"a\r", b"\nb"]), b"a\r\nb");
        assert_eq!(run(Eol::CrToLf, &[b"a\r", b"\nb"]), b"a\nb");
    }

    #[test]
    fn every_chunking_gives_the_same_output() {
        let input = b"x\r\ny\rz\nw\r\r\n\n\r";
        for mode in [
            Eol::Keep,
            Eol::LfToCrLf,
            Eol::CrToCrLf,
            Eol::AnyToCrLf,
            Eol::CrToLf,
        ] {
            let whole = run(mode, &[input]);
            for k in 0..=input.len() {
                assert_eq!(
                    run(mode, &[&input[..k], &input[k..]]),
                    whole,
                    "{mode:?} split {k}"
                );
            }
            let singles: Vec<&[u8]> = input.chunks(1).collect();
            assert_eq!(run(mode, &singles), whole, "{mode:?}");
        }
    }
}
