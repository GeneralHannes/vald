//! The connection to the host: opening it, sending the launch or attach script, and
//! reading the session's output on a thread of its own.

use std::io::{self, Read, Write};
use std::sync::mpsc::Sender;
use std::thread;

use super::Ev;
use super::remote::BOOT;
use crate::link::{Handle, Link};
use crate::term::{self, Delayed};

/// The remote bash's input; with VALD_LAG_MS set, writes arrive late on purpose.
pub(super) enum ToBash {
    Now(std::fs::File),
    Late(Delayed<Vec<u8>>),
}

impl ToBash {
    pub(super) fn send(&mut self, b: &[u8]) -> bool {
        match self {
            ToBash::Now(w) => w.write_all(b).and_then(|_| w.flush()).is_ok(),
            ToBash::Late(d) => d.send(b.to_vec()),
        }
    }
}

/// What the bridge on the host says first.
#[derive(Debug, PartialEq)]
enum Hello {
    /// Bridged to the session in this folder (None: a plain, unresumable session).
    Attached(Option<String>),
    /// The session we asked to reattach to is gone.
    Gone,
}

/// Look for the bridge's hello (`\x1eS <dir>\x1e\n` or `\x1eGONE\x1e\n`) at the start of
/// what's arrived so far; returns it and where the session's own output begins.
fn hello(buf: &[u8]) -> Option<(Hello, usize)> {
    let end = buf.windows(2).position(|w| w == b"\x1e\n")?;
    let line = String::from_utf8_lossy(&buf[..end]);
    let body = &line[line.rfind('\x1e').map_or(0, |i| i + 1)..];
    let hello = if body == "GONE" {
        Hello::Gone
    } else {
        Hello::Attached(
            body.strip_prefix("S ")
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(String::from),
        )
    };
    Some((hello, end + 2))
}

/// Open a connection to the host and send `script` (then `then`) to its bash. A thread
/// reads the connection: it waits for the bridge's hello and then forwards the session's
/// output as `Ev::Bytes`, tagged with `cid`.
pub(super) fn connect(
    link: &Link,
    script: &str,
    then: &str,
    cid: u64,
    tx: Sender<Ev>,
) -> io::Result<(ToBash, Handle)> {
    let remote = link.open_pipes(BOOT)?;
    let mut to = remote.to;
    to.write_all(script.as_bytes())?;
    to.write_all(then.as_bytes())?;
    let lag = term::lag();
    let to_bash = match lag {
        Some(d) => ToBash::Late(Delayed::new(d, move |b: Vec<u8>| {
            to.write_all(&b).and_then(|_| to.flush()).is_ok()
        })),
        None => ToBash::Now(to),
    };
    let mut from = remote.from;
    thread::spawn(move || {
        let t = tx.clone();
        let late = lag.map(|d| Delayed::new(d, move |ev| t.send(ev).is_ok()));
        let deliver = |ev: Ev| match &late {
            Some(d) => d.send(ev),
            None => tx.send(ev).is_ok(),
        };
        let mut chunk = [0u8; 16384];
        let mut pending: Option<Vec<u8>> = Some(Vec::new()); // until the hello
        while let Ok(n) = from.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let data = &chunk[..n];
            let Some(buf) = pending.as_mut() else {
                if !deliver(Ev::Bytes(cid, data.to_vec())) {
                    return;
                }
                continue;
            };
            buf.extend_from_slice(data);
            let Some((said, rest)) = hello(buf) else {
                continue;
            };
            let rest = buf[rest..].to_vec();
            pending = None;
            match said {
                Hello::Gone => {
                    deliver(Ev::SessionGone(cid));
                    return;
                }
                Hello::Attached(dir) => {
                    if !deliver(Ev::Attached(cid, dir))
                        || (!rest.is_empty() && !deliver(Ev::Bytes(cid, rest)))
                    {
                        return;
                    }
                }
            }
        }
        deliver(Ev::Gone(cid));
    });
    Ok((to_bash, remote.handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_attached_with_output_after() {
        let (h, at) = hello(b"\x1eS /h/.cache/vald/s/1.2\x1e\nprompt").unwrap();
        assert_eq!(h, Hello::Attached(Some("/h/.cache/vald/s/1.2".into())));
        assert_eq!(&b"\x1eS /h/.cache/vald/s/1.2\x1e\nprompt"[at..], b"prompt");
    }

    #[test]
    fn hello_variants() {
        assert_eq!(hello(b"motd\n\x1eGONE\x1e\n").unwrap().0, Hello::Gone);
        assert_eq!(hello(b"\x1eS \x1e\n").unwrap().0, Hello::Attached(None)); // unresumable
        assert!(hello(b"\x1eS /half").is_none()); // not all here yet
    }
}
