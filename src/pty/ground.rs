//! Knowing when the output stream is "between things".
//!
//! We may only draw our own predictions onto the terminal when the remote output isn't
//! halfway through an escape sequence or a multi-byte character: otherwise our bytes
//! would land in the middle of it and garble both.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum State {
    #[default]
    Ground,
    Esc,
    /// ESC followed by intermediate bytes, e.g. ESC ( B
    EscInter,
    Csi,
    /// OSC / DCS / APC / PM / SOS: runs until BEL or ESC \
    Str,
    StrEsc,
    /// Inside a UTF-8 character, this many continuation bytes to go.
    Utf8(u8),
}

#[derive(Default)]
pub struct Ground {
    state: State,
}

impl Ground {
    pub fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state = step(self.state, b);
        }
    }

    pub fn at_ground(&self) -> bool {
        self.state == State::Ground
    }
}

fn step(s: State, b: u8) -> State {
    use State::*;
    // CAN and SUB abort any sequence.
    if b == 0x18 || b == 0x1a {
        return Ground;
    }
    match s {
        Ground => match b {
            0x1b => Esc,
            0xc0..=0xdf => Utf8(1),
            0xe0..=0xef => Utf8(2),
            0xf0..=0xf7 => Utf8(3),
            _ => Ground,
        },
        Utf8(n) => match b {
            0x80..=0xbf if n > 1 => Utf8(n - 1),
            0x80..=0xbf => Ground,
            _ => step(Ground, b), // broken character: start over with this byte
        },
        Esc => match b {
            b'[' => Csi,
            b']' | b'P' | b'_' | b'^' | b'X' => Str,
            0x20..=0x2f => EscInter,
            0x1b => Esc,
            _ => Ground,
        },
        EscInter => match b {
            0x20..=0x2f => EscInter,
            _ => Ground,
        },
        Csi => match b {
            0x40..=0x7e => Ground,
            0x1b => Esc,
            _ => Csi,
        },
        Str => match b {
            0x07 => Ground,
            0x1b => StrEsc,
            _ => Str,
        },
        StrEsc => match b {
            b'\\' => Ground,
            0x1b => StrEsc,
            _ => Str,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ends_at_ground(bytes: &[u8]) -> bool {
        let mut g = Ground::default();
        g.feed(bytes);
        g.at_ground()
    }

    #[test]
    fn plain_text() {
        assert!(ends_at_ground(b"hello"));
    }

    #[test]
    fn half_a_csi() {
        assert!(!ends_at_ground(b"x\x1b[3"));
        assert!(ends_at_ground(b"x\x1b[31m"));
    }

    #[test]
    fn osc_title() {
        assert!(!ends_at_ground(b"\x1b]0;title"));
        assert!(ends_at_ground(b"\x1b]0;title\x07"));
        assert!(ends_at_ground(b"\x1b]0;title\x1b\\"));
    }

    #[test]
    fn charset_switch() {
        assert!(!ends_at_ground(b"\x1b("));
        assert!(ends_at_ground(b"\x1b(B"));
    }

    #[test]
    fn utf8_split() {
        let s = "❯".as_bytes();
        assert!(!ends_at_ground(&s[..2]));
        assert!(ends_at_ground(s));
    }
}
