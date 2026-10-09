//! `vald tty --udp`: the client side of UDP mode.
//!
//! It starts `vald __server` on the host over ssh (copying itself there first if the host
//! runs the same OS and CPU and has no matching vald), then talks to it over encrypted UDP.
//! Screen updates arrive as diffs from a state we've confirmed; we draw them in the
//! alternate screen and keep a copy, which the predictor (same as in `vald tty`) uses to
//! show your typing at once. Typing is resent until the server confirms it.
//!
//! Escape: Ctrl-^ then `.` quits even when the server is unreachable (Ctrl-^ twice sends
//! one Ctrl-^).

use std::io::{Read, Write};
use std::net::UdpSocket;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::proto::{Assembler, Crypto, Dir, Down, Up, unhex};
use crate::link::{Link, sq};
use crate::pty::predict::{Predict, Predictor};
use crate::pty::{Overlay, Winch, cell_bytes, tidy};
use crate::term::{self, Keyboard, RawMode};

const HEARTBEAT: Duration = Duration::from_secs(10);
/// How long without a word from the server before saying so on screen.
const QUIET: Duration = Duration::from_secs(3);
const FIRST_CONTACT: Duration = Duration::from_secs(10);

/// VALD_CLIENT_LOG=/path appends what the client sees, for debugging.
fn log(msg: impl FnOnce() -> String) {
    if let Some(path) = std::env::var_os("VALD_CLIENT_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(
            f,
            "{:?} {}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                % 100_000,
            msg()
        );
    }
}

enum Ev {
    Key(Vec<u8>),
    Packet(Vec<u8>),
    Resize,
}

/// This machine's OS and CPU, the way `uname -s` / `uname -m` would print them.
fn local_uname() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        "freebsd" => "FreeBSD",
        other => other,
    };
    let arch = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, a) => a,
    };
    (os, arch)
}

/// Start `vald __server` on the host; returns (address to reach it, port, key).
fn start_server(
    link: &Link,
    rows: u16,
    cols: u16,
    command: Option<&str>,
) -> Result<(String, u16, [u8; 32])> {
    let version = env!("CARGO_PKG_VERSION");
    let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into());
    let mut args = format!("__server --rows {rows} --cols {cols} --term {}", sq(&term));
    if let Some(c) = command {
        args += &format!(" -- {}", sq(c));
    }
    let find = format!(
        r#"v={version}; d="${{XDG_CACHE_HOME:-$HOME/.cache}}/vald/bin"; p="$d/vald-$v-$(uname -s)-$(uname -m)"
if [ ! -x "$p" ] && command -v vald >/dev/null 2>&1 && [ "$(vald --version 2>/dev/null)" = "vald $v" ]; then p=$(command -v vald); fi
if [ -x "$p" ]; then exec "$p" {args}; fi
echo "VALD-NEED $(uname -s) $(uname -m)"
"#
    );
    let reply = run_capture(link, &find, None)?;
    if let Some(found) = parse_reply(&reply) {
        return Ok(found);
    }
    let need = reply
        .lines()
        .find_map(|l| l.strip_prefix("VALD-NEED "))
        .map(str::trim);
    let (os, arch) = local_uname();
    match need {
        Some(n) if n == format!("{os} {arch}") => {
            // Same OS and CPU: copy this very binary over and start it, in one go.
            let upload = format!(
                r#"v={version}; d="${{XDG_CACHE_HOME:-$HOME/.cache}}/vald/bin"; p="$d/vald-$v-$(uname -s)-$(uname -m)"
umask 077; mkdir -p "$d" && cat >"$p.$$" && chmod 700 "$p.$$" && mv -f "$p.$$" "$p" && exec "$p" {args}
"#
            );
            let exe =
                std::fs::read(std::env::current_exe()?).context("reading this vald binary")?;
            let reply = run_capture(link, &upload, Some(&exe))?;
            parse_reply(&reply)
                .with_context(|| format!("starting vald on {}: {}", link.host.name, reply.trim()))
        }
        Some(n) => bail!(
            "UDP mode needs vald {version} on {} ({n}; this machine is {os} {arch}, so vald can't copy itself there). \
             Install it on the host (e.g. `yay -S vald`, `brew install generalhannes/tap/vald`), or use `vald tty` without --udp.",
            link.host.name
        ),
        None => bail!(
            "starting vald on {}: unexpected reply {:?}",
            link.host.name,
            reply.trim()
        ),
    }
}

/// Run a script on the host, optionally feeding it `input`; returns what it printed.
fn run_capture(link: &Link, script: &str, input: Option<&[u8]>) -> Result<String> {
    let mut r = link.open_pipes(script).context("starting ssh")?;
    if let Some(bytes) = input {
        r.to.write_all(bytes)?;
    }
    drop(r.to);
    let mut out = String::new();
    r.from.read_to_string(&mut out)?;
    r.handle.end();
    Ok(out)
}

fn parse_reply(reply: &str) -> Option<(String, u16, [u8; 32])> {
    let line = reply.lines().find_map(|l| l.strip_prefix("VALD-UDP "))?;
    let mut f = line.split_whitespace();
    let port = f.next()?.parse().ok()?;
    let key = unhex(f.next()?)?;
    let ip = f.next()?.to_string();
    Some((ip, port, key))
}

struct Client {
    sock: UdpSocket,
    crypto: Crypto,
    /// Our copy of the screen, at state `have`.
    parser: vt100::Parser,
    have: u64,
    /// Recent screens by state number: the server may diff from any of them (when one of
    /// our confirmations got lost, it starts from an older one than we're at).
    history: std::collections::VecDeque<(u64, vt100::Screen)>,
    assembler: Assembler,
    /// Typed bytes the server hasn't confirmed, starting at session offset `input_at`.
    input: Vec<u8>,
    input_at: u64,
    unacked_since: Option<Instant>,
    srtt: Duration,
    size: (u16, u16),
    last_send: Instant,
    last_heard: Instant,
    heard_ever: bool,
    notice_shown: bool,
    predictor: Predictor,
    overlay: Overlay,
    /// Ctrl-^ was the last key: the next one is an escape command.
    escape_armed: bool,
}

impl Client {
    fn rto(&self) -> Duration {
        (self.srtt * 3 / 2).clamp(Duration::from_millis(30), Duration::from_millis(1000))
    }

    fn send(&mut self, now: Instant) {
        let n = self.input.len().min(1000);
        let up = Up {
            have: self.have,
            input_at: self.input_at,
            input: self.input[..n].to_vec(),
            rows: self.size.1,
            cols: self.size.0,
        };
        let pkt = self.crypto.seal(&up.encode());
        let r = self.sock.send(&pkt);
        log(|| {
            format!(
                "send have={} input={} -> {:?}",
                up.have,
                up.input.len(),
                r.as_ref().map(|_| ()).map_err(|e| e.to_string())
            )
        });
        self.last_send = now;
    }

    /// Keys typed: returns false to quit (the escape sequence).
    fn keys(&mut self, bytes: &[u8], now: Instant, out: &mut Vec<u8>) -> bool {
        let mut pass = Vec::with_capacity(bytes.len());
        for &b in bytes {
            if self.escape_armed {
                self.escape_armed = false;
                match b {
                    b'.' => return false,
                    0x1e => pass.push(0x1e),
                    other => pass.extend([0x1e, other]),
                }
            } else if b == 0x1e {
                self.escape_armed = true;
            } else {
                pass.push(b);
            }
        }
        if pass.is_empty() {
            return true;
        }
        self.input.extend_from_slice(&pass);
        self.unacked_since.get_or_insert(now);
        self.send(now);
        self.predictor.typed(&pass, self.parser.screen(), now);
        self.overlay.erase(self.parser.screen(), out);
        self.overlay.draw(
            &self.predictor.visible(),
            self.predictor.visible_cursor(),
            self.parser.screen(),
            out,
        );
        true
    }

    /// A datagram from the server. Returns false when the session has ended.
    fn packet(&mut self, pkt: &[u8], now: Instant, out: &mut Vec<u8>) -> bool {
        let Some((msg, _)) = self.crypto.open(pkt) else {
            return true;
        };
        let Some(down) = Down::decode(&msg) else {
            return true;
        };
        self.last_heard = now;
        self.heard_ever = true;
        if self.notice_shown {
            self.clear_notice(out);
        }
        // Input the server has confirmed can be forgotten.
        if down.input_done > self.input_at {
            let n = ((down.input_done - self.input_at) as usize).min(self.input.len());
            self.input.drain(..n);
            self.input_at += n as u64;
            if let Some(since) = self.unacked_since.take() {
                self.srtt = (self.srtt * 7 + now.duration_since(since)) / 8;
            }
            if !self.input.is_empty() {
                self.unacked_since = Some(now);
            }
        }
        if let Some((base, state, bytes)) = self.assembler.add(&down)
            && state > self.have
        {
            let from_history = self
                .history
                .iter()
                .find(|(n, _)| *n == base)
                .map(|(_, s)| s.clone());
            if base == self.have || base == 0 || from_history.is_some() {
                self.overlay.erase(self.parser.screen(), out);
                if base == self.have && base != 0 {
                    // The common case: the diff applies to what's on screen.
                    out.extend_from_slice(&bytes);
                    self.parser.process(&bytes);
                } else {
                    // From scratch, or from an older screen: rebuild the new screen on its
                    // own, then update the terminal from what it shows now to that.
                    let (cols, rows) = (self.size.0, self.size.1);
                    let mut next = vt100::Parser::new(rows, cols, 0);
                    if let Some(old) = &from_history
                        && base != 0
                    {
                        next.process(&old.state_formatted());
                    }
                    next.process(&bytes);
                    if base == 0 {
                        out.extend_from_slice(&bytes);
                    } else {
                        out.extend(next.screen().state_diff(self.parser.screen()));
                    }
                    self.parser = next;
                }
                self.have = state;
                self.history
                    .push_back((state, self.parser.screen().clone()));
                while self.history.len() > 32 {
                    self.history.pop_front();
                }
                self.predictor.output(self.parser.screen(), now);
                self.overlay.draw(
                    &self.predictor.visible(),
                    self.predictor.visible_cursor(),
                    self.parser.screen(),
                    out,
                );
            }
            self.send(now); // confirm it (or remind the server where we are)
        } else if down.state < self.have || (down.base < self.have && down.state <= self.have) {
            // The server doesn't know what we have yet: tell it again, but not too often.
            if now.duration_since(self.last_send) > Duration::from_millis(20) {
                self.send(now);
            }
        }
        !(down.ended && down.state <= self.have)
    }

    fn show_notice(&mut self, now: Instant, host: &str, out: &mut Vec<u8>) {
        let secs = now.duration_since(self.last_heard).as_secs();
        let text =
            format!(" vald: no contact with {host} for {secs} s; still trying (Ctrl-^ . to quit) ");
        let width = self.size.0 as usize;
        let text: String = text.chars().take(width).collect();
        out.extend(format!("\x1b7\x1b[1;1H\x1b[0;7m{text:<width$}\x1b[0m\x1b8").as_bytes());
        out.extend(self.parser.screen().attributes_formatted());
        self.notice_shown = true;
    }

    fn clear_notice(&mut self, out: &mut Vec<u8>) {
        let screen = self.parser.screen();
        for c in 0..self.size.0 {
            out.extend(cell_bytes(screen, 0, c).as_bytes());
        }
        out.extend(screen.attributes_formatted());
        let (r, c) = screen.cursor_position();
        out.extend(format!("\x1b[{};{}H", r + 1, c + 1).as_bytes());
        self.notice_shown = false;
    }
}

pub fn run(link: &Link, command: Option<&str>, mode: Predict) -> Result<i32> {
    let (cols, rows) = term::size();
    let t0 = Instant::now();
    let (ip, port, key) = start_server(link, rows, cols, command)?;
    log(|| {
        format!(
            "server started in {} ms: {ip}:{port}",
            t0.elapsed().as_millis()
        )
    });
    let sock = UdpSocket::bind(if ip.contains(':') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    })?;
    sock.connect((ip.as_str(), port))
        .with_context(|| format!("UDP to {ip}:{port}"))?;
    let recv = sock.try_clone()?;

    let (tx, rx) = mpsc::channel();
    let tx_net = tx.clone();
    thread::spawn(move || {
        let mut buf = vec![0u8; 65536];
        while let Ok(n) = recv.recv(&mut buf) {
            if tx_net.send(Ev::Packet(buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    let tx_keys = tx.clone();
    let keyboard = Keyboard::spawn(move |b| tx_keys.send(Ev::Key(b)).is_ok());
    let tx_winch = tx.clone();
    let winch = Winch::listen(move || tx_winch.send(Ev::Resize).is_ok());

    let raw = RawMode::on()?;
    term::put("\x1b[?1049h\x1b[H\x1b[2J");
    let now = Instant::now();
    let mut c = Client {
        sock,
        crypto: Crypto::new(&key, Dir::ToServer),
        parser: vt100::Parser::new(rows, cols, 0),
        have: 0,
        history: std::collections::VecDeque::new(),
        assembler: Assembler::default(),
        input: Vec::new(),
        input_at: 0,
        unacked_since: None,
        srtt: Duration::from_millis(100),
        size: (cols, rows),
        last_send: now,
        last_heard: now,
        heard_ever: false,
        notice_shown: false,
        predictor: Predictor::new(mode),
        overlay: Overlay::default(),
        escape_armed: false,
    };
    c.send(now); // hello: the server learns where we are

    let result = loop {
        let now = Instant::now();
        let mut deadline = c.last_send + HEARTBEAT;
        if !c.input.is_empty() {
            deadline = deadline.min(c.last_send + c.rto());
        }
        if c.predictor.pending() {
            deadline = deadline.min(now + Duration::from_millis(40));
        }
        let quiet_since = c.last_heard + QUIET;
        if c.heard_ever {
            // Tick once a second while the server is quiet, to keep the notice current.
            let next_tick = if now >= quiet_since {
                now + Duration::from_secs(1)
            } else {
                quiet_since
            };
            deadline = deadline.min(next_tick);
        } else {
            // Until the server answers, our hello may have been lost: repeat it.
            deadline = deadline
                .min(c.last_heard + FIRST_CONTACT)
                .min(c.last_send + Duration::from_millis(200));
        }
        let ev = rx.recv_timeout(deadline.saturating_duration_since(now));
        let now = Instant::now();
        let mut out = Vec::new();
        match ev {
            Ok(Ev::Key(bytes)) => {
                if !c.keys(&bytes, now, &mut out) {
                    break Ok(0);
                }
            }
            Ok(Ev::Packet(p)) => {
                if !c.packet(&p, now, &mut out) {
                    term::put_bytes(&out);
                    break Ok(0);
                }
            }
            Ok(Ev::Resize) => {
                c.size = term::size();
                c.send(now);
            }
            Err(RecvTimeoutError::Disconnected) => break Ok(0),
            Err(RecvTimeoutError::Timeout) => {
                if !c.heard_ever && now >= c.last_heard + FIRST_CONTACT {
                    break Err(anyhow::anyhow!(
                        "no reply over UDP from {ip}:{port}. A firewall may be blocking UDP 60001-61000 on {}; \
                         `vald tty` without --udp works over plain ssh.",
                        link.host.name
                    ));
                }
                if !c.input.is_empty() && now >= c.last_send + c.rto() {
                    c.send(now); // resend unconfirmed typing
                } else if !c.heard_ever && now >= c.last_send + Duration::from_millis(200) {
                    c.send(now); // hello again
                } else if now >= c.last_send + HEARTBEAT {
                    c.send(now);
                }
                if c.predictor.check(c.parser.screen(), now) {
                    c.overlay.erase(c.parser.screen(), &mut out);
                    c.overlay.draw(
                        &c.predictor.visible(),
                        c.predictor.visible_cursor(),
                        c.parser.screen(),
                        &mut out,
                    );
                }
                if c.heard_ever && now >= quiet_since {
                    c.show_notice(now, &link.host.name, &mut out);
                }
            }
        }
        if !out.is_empty() {
            term::put_bytes(&out);
        }
    };

    let mut out = Vec::new();
    c.overlay.erase(c.parser.screen(), &mut out);
    term::put_bytes(&out);
    tidy(c.parser.screen());
    term::put("\x1b[?1049l");
    drop(winch);
    drop(keyboard);
    drop(raw);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_parsing() {
        let k = "ab".repeat(32);
        let (ip, port, key) =
            parse_reply(&format!("motd noise\nVALD-UDP 60123 {k} 10.0.0.5\n")).unwrap();
        assert_eq!((ip.as_str(), port, key[0]), ("10.0.0.5", 60123, 0xab));
        assert!(parse_reply("VALD-NEED Linux x86_64\n").is_none());
    }

    #[test]
    fn uname_mapping() {
        let (os, arch) = local_uname();
        assert!(!os.is_empty() && !arch.is_empty());
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!((os, arch), ("Darwin", "arm64"));
        }
    }
}
