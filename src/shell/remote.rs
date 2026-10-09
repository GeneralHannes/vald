//! The remote side: the bash we keep running on the host, and reading what it prints.
//!
//! After each command bash prints a hidden marker, `\x1e<code> <dir>\x1e`, which tells us
//! the command finished, its exit code, and the directory it left us in. Completion
//! answers end with `\x1eC\x1e`. The byte \x1e ("record separator") doesn't turn up in
//! normal output, so it's a safe fence.

pub const MARK: u8 = 0x1e;

/// Sent once to the remote bash before anything else.
pub const SETUP: &str = r#"exec 2>&1
shopt -s expand_aliases
export TERM=xterm-256color CLICOLOR=1 CLICOLOR_FORCE=1 PAGER=cat GIT_PAGER=cat
if ls --color=always / >/dev/null 2>&1; then alias ls='ls -C --color=always'; else alias ls='ls -C -G'; fi
alias grep='grep --color=always'
__vald_complete() {
  local w=$1 home=0 c
  case $w in "~"|"~/"*) w=$HOME${w#\~}; home=1 ;; esac
  {
    if [ "$2" = 1 ] && [[ $w != */* ]]; then compgen -c -- "$w"; else compgen -f -- "$w"; fi
  } 2>/dev/null | grep -v '^__vald' | sort -u | head -n 500 | while IFS= read -r c; do
    [ -d "$c" ] && c="$c/"
    [ $home = 1 ] && c="~${c#"$HOME"}"
    printf '%s\n' "$c"
  done
  printf '\036C\036\n'
}
cd ~
printf '\036INIT %s %s\036\n' "$$" "$HOME"
printf '\036%d %s\036\n' 0 "$PWD"
"#;

/// The login shell sets up PATH and friends; then bash takes over, reading our lines.
pub const BOOT: &str = r#"exec "$SHELL" -lc 'exec bash --noprofile --norc'"#;

#[derive(Debug, PartialEq)]
pub enum Msg {
    Out(Vec<u8>),
    Init { pid: String, home: String },
    Done { code: i32, dir: String },
    Completed,
}

/// Splits the remote byte stream into output and markers, however the reads happen to
/// chop it up.
#[derive(Default)]
pub struct Splitter {
    buf: Vec<u8>,
    skip_newline: bool,
}

impl Splitter {
    pub fn feed(&mut self, mut data: &[u8]) -> Vec<Msg> {
        if self.skip_newline && data.first() == Some(&b'\n') {
            data = &data[1..];
        }
        self.skip_newline = false;
        self.buf.extend_from_slice(data);

        let mut msgs = Vec::new();
        loop {
            let Some(start) = self.buf.iter().position(|&b| b == MARK) else {
                if !self.buf.is_empty() {
                    msgs.push(Msg::Out(std::mem::take(&mut self.buf)));
                }
                break;
            };
            if start > 0 {
                msgs.push(Msg::Out(self.buf.drain(..start).collect()));
            }
            let Some(end) = self.buf[1..].iter().position(|&b| b == MARK).map(|p| p + 1) else {
                break; // the rest of the marker is still on its way
            };
            let body = String::from_utf8_lossy(&self.buf[1..end]).into_owned();
            let mut cut = end + 1;
            match self.buf.get(cut) {
                Some(b'\n') => cut += 1,
                None => self.skip_newline = true,
                _ => {}
            }
            self.buf.drain(..cut);
            msgs.push(parse_marker(&body));
        }
        msgs
    }
}

fn parse_marker(body: &str) -> Msg {
    if body == "C" {
        return Msg::Completed;
    }
    if let Some(rest) = body.strip_prefix("INIT ") {
        let (pid, home) = rest.split_once(' ').unwrap_or((rest, ""));
        return Msg::Init {
            pid: pid.into(),
            home: home.into(),
        };
    }
    let (code, dir) = body.split_once(' ').unwrap_or((body, ""));
    Msg::Done {
        code: code.parse().unwrap_or(1),
        dir: dir.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_then_marker() {
        let mut s = Splitter::default();
        let m = s.feed(b"hello\n\x1e0 /tmp\x1e\n");
        assert_eq!(
            m,
            vec![
                Msg::Out(b"hello\n".to_vec()),
                Msg::Done {
                    code: 0,
                    dir: "/tmp".into()
                }
            ]
        );
    }

    #[test]
    fn marker_split_across_reads() {
        let mut s = Splitter::default();
        assert_eq!(s.feed(b"x\x1e12 /a b"), vec![Msg::Out(b"x".to_vec())]);
        assert_eq!(
            s.feed(b"\x1e"),
            vec![Msg::Done {
                code: 12,
                dir: "/a b".into()
            }]
        );
        assert_eq!(s.feed(b"\nnext"), vec![Msg::Out(b"next".to_vec())]); // its newline is eaten
    }

    #[test]
    fn init_and_completion() {
        let mut s = Splitter::default();
        let m = s.feed(b"\x1eINIT 42 /home/me\x1e\na/\nb\n\x1eC\x1e\n");
        assert_eq!(
            m,
            vec![
                Msg::Init {
                    pid: "42".into(),
                    home: "/home/me".into()
                },
                Msg::Out(b"a/\nb\n".to_vec()),
                Msg::Completed
            ]
        );
    }
}
