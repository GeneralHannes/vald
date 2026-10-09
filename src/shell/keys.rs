//! Raw terminal bytes → keys.

#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Back,
    Del,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    WordLeft,
    WordRight,
    /// Ctrl plus a letter: Ctrl-C is `Ctrl('c')`.
    Ctrl(char),
}

/// Parse as many whole keys as `pending` holds. A key that's only half there (part of
/// an escape sequence or of a multi-byte character) stays in `pending` for next time.
pub fn parse(pending: &mut Vec<u8>) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut i = 0;
    while i < pending.len() {
        let b = pending[i];
        match b {
            b'\r' | b'\n' => {
                keys.push(Key::Enter);
                i += 1;
            }
            b'\t' => {
                keys.push(Key::Tab);
                i += 1;
            }
            127 | 8 => {
                keys.push(Key::Back);
                i += 1;
            }
            0x1b => match escape(&pending[i..]) {
                Esc::Incomplete => break,
                Esc::Key(key, len) => {
                    keys.extend(key);
                    i += len;
                }
            },
            1..=31 => {
                keys.push(Key::Ctrl((b'a' + b - 1) as char));
                i += 1;
            }
            0 => i += 1,
            _ => {
                // UTF-8: the first byte says how long the character is.
                let width = match b {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                if i + width > pending.len() {
                    break;
                }
                if let Ok(s) = std::str::from_utf8(&pending[i..i + width]) {
                    keys.extend(s.chars().map(Key::Char));
                }
                i += width;
            }
        }
    }
    pending.drain(..i);
    keys
}

enum Esc {
    Incomplete,
    /// The key (if we know it) and how many bytes it used.
    Key(Option<Key>, usize),
}

/// `s` starts with ESC. Arrows are ESC [ A; Delete is ESC [ 3 ~; Ctrl-arrows are
/// ESC [ 1 ; 5 C; Alt-b / Alt-f are ESC b / ESC f.
fn escape(s: &[u8]) -> Esc {
    let Some(&second) = s.get(1) else {
        return Esc::Incomplete;
    };
    match second {
        b'[' | b'O' => {}
        b'b' => return Esc::Key(Some(Key::WordLeft), 2),
        b'f' => return Esc::Key(Some(Key::WordRight), 2),
        b'\x7f' => return Esc::Key(Some(Key::Ctrl('w')), 2), // Alt-Backspace
        _ => return Esc::Key(None, 1),                       // a lone Escape: drop it
    }
    // Parameters (digits and ;) then one final byte in @..~
    let Some(p) = s[2..].iter().position(|x| (0x40..=0x7e).contains(x)) else {
        return Esc::Incomplete;
    };
    let params = &s[2..2 + p];
    let fin = s[2 + p];
    let ctrl_or_alt = params.ends_with(b";5") || params.ends_with(b";3");
    let key = match (params, fin) {
        (_, b'C') if ctrl_or_alt => Some(Key::WordRight),
        (_, b'D') if ctrl_or_alt => Some(Key::WordLeft),
        (_, b'A') => Some(Key::Up),
        (_, b'B') => Some(Key::Down),
        (_, b'C') => Some(Key::Right),
        (_, b'D') => Some(Key::Left),
        (_, b'H') => Some(Key::Home),
        (_, b'F') => Some(Key::End),
        (b"3", b'~') => Some(Key::Del),
        (b"1" | b"7", b'~') => Some(Key::Home),
        (b"4" | b"8", b'~') => Some(Key::End),
        _ => None,
    };
    Esc::Key(key, 3 + p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> Vec<Key> {
        let mut p = bytes.to_vec();
        parse(&mut p)
    }

    #[test]
    fn letters_and_enter() {
        assert_eq!(
            keys(b"ls\r"),
            vec![Key::Char('l'), Key::Char('s'), Key::Enter]
        );
    }

    #[test]
    fn arrows_and_delete() {
        assert_eq!(
            keys(b"\x1b[A\x1b[D\x1b[3~"),
            vec![Key::Up, Key::Left, Key::Del]
        );
        assert_eq!(keys(b"\x1bOH"), vec![Key::Home]);
    }

    #[test]
    fn word_motion() {
        assert_eq!(keys(b"\x1b[1;5D\x1bf"), vec![Key::WordLeft, Key::WordRight]);
    }

    #[test]
    fn control_keys() {
        assert_eq!(
            keys(&[3, 4, 9]),
            vec![Key::Ctrl('c'), Key::Ctrl('d'), Key::Tab]
        );
    }

    #[test]
    fn half_an_escape_waits() {
        let mut p = b"a\x1b[".to_vec();
        assert_eq!(parse(&mut p), vec![Key::Char('a')]);
        assert_eq!(p, b"\x1b[");
        p.extend_from_slice(b"B");
        assert_eq!(parse(&mut p), vec![Key::Down]);
        assert!(p.is_empty());
    }

    #[test]
    fn utf8_split_across_reads() {
        let bytes = "é❯".as_bytes();
        let mut p = bytes[..2].to_vec(); // é complete, ❯ not started
        assert_eq!(parse(&mut p), vec![Key::Char('é')]);
        p.extend_from_slice(&bytes[2..3]); // first byte of ❯
        assert_eq!(parse(&mut p), vec![]);
        p.extend_from_slice(&bytes[3..]);
        assert_eq!(parse(&mut p), vec![Key::Char('❯')]);
    }
}
