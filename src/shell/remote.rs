//! The remote side: the bash we keep running on the host, and reading what it prints.
//!
//! After each command bash prints a hidden marker, `\x1e<code> <dir>\x1e`, which tells us
//! the command finished, its exit code, and the directory it left us in. Completion
//! answers end with `\x1eC\x1e`. The byte \x1e ("record separator") doesn't turn up in
//! normal output, so it's a safe fence.

pub const MARK: u8 = 0x1e;

/// What the host runs: plain bash, reading everything else from us. `exec bash ...` reads
/// the same in sh, bash, zsh and fish, so it works whatever your login shell is, with no
/// extra shell in between.
pub const BOOT: &str = "exec bash --noprofile --norc";

/// Where the host keeps a copy of your login environment, in bash syntax.
const ENV_CACHE: &str = r#""${XDG_CACHE_HOME:-$HOME/.cache}/vald/login-env""#;

/// The first thing sent to that bash.
///
/// Your login shell's startup files (.zprofile, .bash_profile...) set PATH and the rest,
/// but running them costs real time on every connect. So their result is saved on the
/// host (with the right `ls` colour flag, worked out once) and bash loads that copy
/// straight away. Once the session is ready, a fresh copy is made in the background if
/// this one is over 10 minutes old (always, on bash < 5). Only the very first connect
/// waits for the login shell. The copy is private to you (mode 600), since a
/// profile may export tokens.
pub const SETUP: &str = r#"exec 2>&1
__c=__CACHE__
__vald_save() {
  umask 077
  mkdir -p "${__c%/*}"
  find "${__c%/*}" -name 'login-env.*' -mmin +1 -delete 2>/dev/null
  {
    "$SHELL" -lc 'exec bash --noprofile --norc -c "export -p"' </dev/null 2>/dev/null |
      grep -Ev '^declare -x (SSH_[A-Z_]*|PWD|OLDPWD|SHLVL|_|TERM|COLUMNS|LINES|XDG_SESSION_[A-Z_]*|__vald[A-Za-z_]*)(=|$)'
    if ls --color=always / >/dev/null 2>&1; then echo "alias ls='ls -C --color=always'"; else echo "alias ls='ls -C -G'"; fi
    echo "__vald_saved=$(date +%s)"
  } >"$__c.$$" && mv "$__c.$$" "$__c"
}
[ -s "$__c" ] || (__vald_save) </dev/null >/dev/null 2>&1
. "$__c" 2>/dev/null
shopt -s expand_aliases
export TERM=xterm-256color CLICOLOR=1 CLICOLOR_FORCE=1 PAGER=cat GIT_PAGER=cat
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
[ -n "$__vald_d" ] && trap 'printf "\036EXIT\036\n"; rm -f "$__vald_d.in" "$__vald_d.out" "$__vald_d.pid" "$__vald_d.att"' EXIT
cd ~
printf '\036INIT %s %s\036\n' "$$" "$HOME"
printf '\036%d %s\036\n' 0 "$PWD"
if [ -z "$EPOCHSECONDS" ] || [ $((EPOCHSECONDS - ${__vald_saved:-0})) -gt 600 ]; then (__vald_save &) >/dev/null 2>&1 </dev/null; fi
# Tidy up old sessions, at most every 10 minutes: ones whose shell is gone, and ones
# abandoned for a day (nobody attached, nothing printed in 24 h: vald was killed and
# never came back). Bash built-ins only, apart from one find per abandoned candidate.
__r="${__vald_d%/*}/.tidied"; __t=0; [ -r "$__r" ] && read -r __t <"$__r"
if [ -n "$__vald_d" ] && { [ -z "$EPOCHSECONDS" ] || [ $((EPOCHSECONDS - ${__t:-0})) -gt 600 ]; }; then
  echo "${EPOCHSECONDS:-0}" >"$__r"
  ( for __p in "${__vald_d%/*}"/*.pid; do
      __o=${__p%.pid}; __k=; __a=; read -r __k <"$__p"; read -r __a _ <"$__o.att"
      if ! kill -0 "$__k" 2>/dev/null; then rm -f "$__o".*
      elif ! kill -0 "$__a" 2>/dev/null && [ -n "$(find "$__o.out" -mmin +1440 2>/dev/null)" ]; then kill "$__k"; rm -f "$__o".*; fi
    done & ) >/dev/null 2>&1 </dev/null
fi
"#;

pub fn setup() -> String {
    SETUP.replace("__CACHE__", ENV_CACHE)
}

/// Where sessions live on the host. Session `X` is a few files: `X.in` (a FIFO its shell
/// reads), `X.out` (everything it prints, appended), `X.pid` (its shell) and `X.att` (the
/// bridge currently attached).
const SESSIONS: &str = r#""${XDG_CACHE_HOME:-$HOME/.cache}/vald/s""#;

/// Sent first, to the plain bash that ssh started: it makes the session and then becomes
/// the bridge between our connection and it.
///
/// The session's shell runs detached, reading commands from a FIFO it holds open for
/// writing too, so it never sees end-of-file: when the connection drops, it just waits.
/// Everything it prints goes to a file. The bridge is `cat` (us → FIFO) and `tail -f`
/// (file → us); reconnecting means a new bridge from the byte we last saw (`attach`).
/// If the FIFO can't be made, this bash runs the session itself, unresumable.
///
/// Every command here is on the startup path, so it starts as few programs as it can:
/// mkdir only the first time, bash's own `trap` instead of nohup, and the tidy-up of
/// old sessions happens later, in the background (see SETUP). Nothing may follow `fi`:
/// bash reads the whole `if` before running it, and `cat` takes over the input after.
const LAUNCH: &str = r#"umask 077; __s=__SESSIONS__; __vald_d="$__s/$$.$RANDOM"
if { [ -d "$__s" ] || mkdir -p "$__s"; } && mkfifo "$__vald_d.in" && : >"$__vald_d.out"; then
  # The session's shell is started from a subshell that exits at once, so it doesn't
  # belong to this bridge (which a newer connection may kill). set -m: a plain
  # background job starts with Ctrl-C ignored, which every command run in the
  # session would inherit; with job control on it doesn't.
  ( set -m; trap '' HUP; export __vald_d
    bash --noprofile --norc 0<>"$__vald_d.in" >>"$__vald_d.out" 2>&1 &
    echo $! >"$__vald_d.pid" )
  exec 2>/dev/null
  printf '\036S %s\036\n' "$__vald_d"
  tail -c +1 -f "$__vald_d.out" & __t=$!
  cat <&0 >"$__vald_d.in" & __c=$!
  echo "$$ $__t $__c" >"$__vald_d.att"
  wait $__c; kill $__t; exit
else
  printf '\036S \036\n'
fi
"#;

/// Shell code that loads the saved login environment, if there is one.
pub fn load_env() -> String {
    format!("[ -r {ENV_CACHE} ] && . {ENV_CACHE} 2>/dev/null")
}

pub fn launch() -> String {
    LAUNCH.replace("__SESSIONS__", SESSIONS)
}

/// Reconnect to session `id` (its path without extension), replaying its output from
/// byte `from` (0-based).
///
/// All in one `{ }` block: bash reads a whole block before running it. Otherwise the
/// background `cat` (which forwards everything after the script to the session) could
/// win the race for the script's own last lines and hand `exit` to the session.
pub fn attach(id: &str, from: u64) -> String {
    format!(
        r#"{{
__vald_d={id}
if ! [ -p "$__vald_d.in" ] || ! kill -0 "$(cat "$__vald_d.pid" 2>/dev/null)" 2>/dev/null; then printf '\036GONE\036\n'; exit; fi
exec 2>/dev/null
[ -f "$__vald_d.att" ] && kill $(cat "$__vald_d.att")
printf '\036S %s\036\n' "$__vald_d"
tail -c +{start} -f "$__vald_d.out" & __t=$!
cat <&0 >"$__vald_d.in" & __c=$!
echo "$$ $__t $__c" >"$__vald_d.att"
wait $__c; kill $__t; exit
}}
"#,
        id = crate::link::sq(id),
        start = from + 1
    )
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    Out(Vec<u8>),
    /// The session's shell has ended (it ran `exit`).
    Exit,
    Init {
        pid: String,
        home: String,
    },
    Done {
        code: i32,
        dir: String,
    },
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
    if body == "EXIT" {
        return Msg::Exit;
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
    fn attach_is_one_block_so_cat_cannot_take_its_lines() {
        let script = attach("/home/me/.cache/vald/s/1.2", 41);
        assert!(script.starts_with("{\n") && script.trim_end().ends_with('}'));
        assert!(script.contains("tail -c +42 -f"));
        assert!(script.contains("__vald_d='/home/me/.cache/vald/s/1.2'"));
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
