//! `vald __server`: the host side of UDP mode.
//!
//! Started over ssh. It picks a UDP port, makes a fresh key, prints both (so the client
//! can read them from the ssh session), detaches from ssh, and runs your shell in a
//! terminal. From then on it keeps its own copy of that terminal's screen and sends the
//! client the difference between the screen now and the last screen the client confirmed,
//! as soon as anything changes. Lost datagrams don't matter: the next one starts from a
//! state the client is known to have.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::proto::{Crypto, Dir, Up, fragments, hex, new_key};
use crate::pty::{spawn_in_pty, winsize};

/// Shortest gap between screen updates: fast enough to feel instant, slow enough that a
/// flood of output turns into a few big diffs rather than thousands of tiny ones.
const FRAME: Duration = Duration::from_millis(8);
/// Keep NAT mappings alive and let the client know we're here.
const HEARTBEAT: Duration = Duration::from_secs(10);
/// Give up if the client never shows up, or vanishes for a day.
const NEVER_CAME: Duration = Duration::from_secs(60);
const ABANDONED: Duration = Duration::from_secs(24 * 3600);

pub struct Args {
    pub rows: u16,
    pub cols: u16,
    pub term: String,
    pub command: Option<String>,
}

/// The address the client used to reach this host over ssh ($SSH_CONNECTION), so it can
/// send UDP to the same place.
fn reachable_ip() -> String {
    std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|c| c.split_whitespace().nth(2).map(String::from))
        .unwrap_or_else(|| "127.0.0.1".into())
}

fn bind(ip: &str) -> Result<UdpSocket> {
    let any = if ip.contains(':') { "::" } else { "0.0.0.0" };
    let start = 60001 + (std::process::id() % 1000) as u16;
    for i in 0..1000u16 {
        let port = 60001 + (start - 60001 + i) % 1000;
        if let Ok(s) = UdpSocket::bind((any, port)) {
            return Ok(s);
        }
    }
    bail!("no free UDP port in 60001-61000")
}

/// Leave the ssh session behind: our parent (ssh's shell) returns at once, and we carry
/// on in a new session with no terminal and no ties to that connection.
fn daemonize() {
    unsafe {
        match libc::fork() {
            -1 => return,
            0 => {}
            _ => libc::_exit(0),
        }
        libc::setsid();
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::dup2(null, 1);
            libc::dup2(null, 2);
            if null > 2 {
                libc::close(null);
            }
        }
    }
}

/// VALD_SERVER_LOG=/path appends what the server sees, for debugging.
fn log(msg: impl FnOnce() -> String) {
    if let Some(path) = std::env::var_os("VALD_SERVER_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(f, "{}", msg());
    }
}

pub fn serve(args: Args) -> Result<i32> {
    let ip = reachable_ip();
    let sock = bind(&ip)?;
    let port = sock.local_addr()?.port();
    let key = new_key();
    {
        let mut out = std::io::stdout().lock();
        writeln!(out, "VALD-UDP {port} {} {ip}", hex(&key))?;
        out.flush()?;
    }
    daemonize();
    log(|| {
        format!(
            "listening on {:?}, telling the client {ip}:{port}",
            sock.local_addr()
        )
    });

    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let mut cmd = Command::new(&shell);
    match &args.command {
        Some(c) => cmd.args(["-lc", c]),
        None => cmd.arg("-l"),
    };
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    cmd.env("TERM", &args.term);
    let (mut child, master) =
        spawn_in_pty(cmd, args.cols, args.rows).context("starting the shell")?;
    let mut from_pty = master.try_clone()?;
    let mut to_pty = master;
    unsafe {
        let fl = libc::fcntl(from_pty.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(from_pty.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
    sock.set_nonblocking(true)?;

    let mut s = State::new(key, args.rows, args.cols);
    let mut queries = Queries::default();
    let started = Instant::now();
    let mut buf = vec![0u8; 65536];
    loop {
        let now = Instant::now();
        let wait = s.next_deadline(now);
        let timeout = wait
            .map(|d| d.saturating_duration_since(now).as_millis().min(60_000) as i32)
            .unwrap_or(10_000);
        let mut fds = [
            libc::pollfd {
                fd: sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: from_pty.as_raw_fd(),
                events: if s.ended { 0 } else { libc::POLLIN },
                revents: 0,
            },
        ];
        unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout) };
        let now = Instant::now();

        // The terminal's output.
        if !s.ended {
            loop {
                match from_pty.read(&mut buf) {
                    Ok(0) => {
                        s.ended = true;
                        break;
                    }
                    Ok(n) => {
                        let parser = &mut s.parser;
                        queries.split(&buf[..n], |piece| match piece {
                            Piece::Bytes(b) => parser.process(b),
                            Piece::Query(q) => {
                                let _ = to_pty.write_all(&answer(q, parser.screen()));
                            }
                        });
                        s.dirty = true;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        s.ended = true; // EIO: the shell (and everything on its terminal) is gone
                        break;
                    }
                }
            }
        }

        // The client.
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let Some((msg, newest)) = s.crypto.open(&buf[..n]) else {
                        continue;
                    };
                    let Some(up) = Up::decode(&msg) else { continue };
                    if newest || s.client.is_none() {
                        s.client = Some(from); // roaming: follow the client to new addresses
                    }
                    s.last_contact = now;
                    log(|| {
                        format!(
                            "from {from}: have={} input={} newest={newest}",
                            up.have,
                            up.input.len()
                        )
                    });
                    if let Some(input) = s.receive(up, now) {
                        let _ = to_pty.write_all(&input);
                    }
                    if let Some((rows, cols)) = s.resize.take() {
                        let ws = winsize(cols, rows);
                        unsafe { libc::ioctl(to_pty.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        if let Some(to) = s.client {
            let pkts = s.outgoing(now);
            if !pkts.is_empty() {
                log(|| {
                    format!(
                        "send {} datagram(s) state={} acked={}",
                        pkts.len(),
                        s.state,
                        s.acked
                    )
                });
            }
            for pkt in pkts {
                let _ = sock.send_to(&pkt, to);
            }
        }

        if s.ended
            && (s.acked >= s.state
                || now.duration_since(s.ended_at.get_or_insert(now).to_owned())
                    > Duration::from_secs(5))
        {
            break;
        }
        let gone = match s.client {
            None => now.duration_since(started) > NEVER_CAME,
            Some(_) => now.duration_since(s.last_contact) > ABANDONED,
        };
        if gone {
            log(|| "client never came or is gone: exiting".into());
            let _ = child.kill();
            break;
        }
    }
    let _ = child.wait();
    Ok(0)
}

/// Questions programs ask their terminal. In UDP mode the terminal is ours (a screen we
/// keep on the server), so we answer, as a real terminal would; programs like nvim wait
/// for these answers.
const QUERIES: &[&[u8]] = &[
    b"\x1b[6n",
    b"\x1b[5n",
    b"\x1b[c",
    b"\x1b[0c",
    b"\x1b[>c",
    b"\x1b[>0c",
];

/// Splits terminal output into plain bytes and queries, carrying a query that's cut off
/// at the end of one read over to the next.
#[derive(Default)]
pub struct Queries {
    carry: Vec<u8>,
}

pub enum Piece<'a> {
    Bytes(&'a [u8]),
    Query(&'static [u8]),
}

impl Queries {
    /// Run `f` over the pieces of `data` (plus anything carried over), in order.
    pub fn split(&mut self, data: &[u8], mut f: impl FnMut(Piece)) {
        let mut all = std::mem::take(&mut self.carry);
        all.extend_from_slice(data);
        let mut start = 0;
        let mut i = 0;
        while i < all.len() {
            if all[i] == 0x1b {
                if let Some(q) = QUERIES.iter().find(|q| all[i..].starts_with(q)) {
                    f(Piece::Bytes(&all[start..i]));
                    f(Piece::Query(q));
                    i += q.len();
                    start = i;
                    continue;
                }
                // Cut off mid-query at the end: keep it for the next read.
                if QUERIES.iter().any(|q| q.starts_with(&all[i..])) && all.len() - i < 4 {
                    f(Piece::Bytes(&all[start..i]));
                    self.carry = all[i..].to_vec();
                    return;
                }
            }
            i += 1;
        }
        f(Piece::Bytes(&all[start..]));
    }
}

/// The answer a terminal gives to `query`, with the cursor where `screen` has it.
pub fn answer(query: &[u8], screen: &vt100::Screen) -> Vec<u8> {
    match query {
        b"\x1b[6n" => {
            let (r, c) = screen.cursor_position();
            format!("\x1b[{};{}R", r + 1, c + 1).into_bytes()
        }
        b"\x1b[5n" => b"\x1b[0n".to_vec(),
        b"\x1b[>c" | b"\x1b[>0c" => b"\x1b[>1;10;0c".to_vec(),
        _ => b"\x1b[?62;22c".to_vec(), // a VT220 with ANSI colour
    }
}

/// Everything the server tracks; separate from the I/O so it can be tested.
pub struct State {
    pub crypto: Crypto,
    pub parser: vt100::Parser,
    /// Screens we've sent, by state number, oldest first; diffs start from one of these.
    sent: VecDeque<(u64, vt100::Screen)>,
    /// Newest state number sent, and newest the client has confirmed.
    pub state: u64,
    pub acked: u64,
    pub dirty: bool,
    pub ended: bool,
    pub ended_at: Option<Instant>,
    input_done: u64,
    /// An ack for input is owed even if the screen doesn't change.
    owe_ack: bool,
    pub client: Option<SocketAddr>,
    pub last_contact: Instant,
    last_frame: Instant,
    last_send: Instant,
    sent_at: VecDeque<(u64, Instant)>,
    srtt: Duration,
    pub resize: Option<(u16, u16)>,
}

impl State {
    pub fn new(key: [u8; 32], rows: u16, cols: u16) -> State {
        let long_ago = Instant::now() - Duration::from_secs(3600);
        State {
            crypto: Crypto::new(&key, Dir::ToClient),
            parser: vt100::Parser::new(rows, cols, 0),
            sent: VecDeque::new(),
            state: 0,
            acked: 0,
            dirty: true,
            ended: false,
            ended_at: None,
            input_done: 0,
            owe_ack: false,
            client: None,
            last_contact: Instant::now(),
            last_frame: long_ago,
            last_send: long_ago,
            sent_at: VecDeque::new(),
            srtt: Duration::from_millis(100),
            resize: None,
        }
    }

    /// Resend if the client hasn't confirmed our newest state after this long.
    fn rto(&self) -> Duration {
        (self.srtt * 3 / 2).clamp(Duration::from_millis(30), Duration::from_millis(1000))
    }

    /// A message from the client; returns input bytes not seen before.
    pub fn receive(&mut self, up: Up, now: Instant) -> Option<Vec<u8>> {
        if up.have > self.acked && self.sent.iter().any(|(n, _)| *n == up.have) {
            self.acked = up.have;
            if let Some(&(_, at)) = self.sent_at.iter().find(|(n, _)| *n == up.have) {
                let sample = now.duration_since(at);
                self.srtt = (self.srtt * 7 + sample) / 8;
            }
            // Older screens can't be a starting point any more.
            while self.sent.len() > 1 && self.sent.front().is_some_and(|(n, _)| *n < self.acked) {
                self.sent.pop_front();
            }
            self.sent_at.retain(|(n, _)| *n > self.acked);
        }
        let (rows, cols) = self.parser.screen().size();
        if up.rows > 0 && up.cols > 0 && (up.rows, up.cols) != (rows, cols) {
            self.parser.screen_mut().set_size(up.rows, up.cols);
            self.resize = Some((up.rows, up.cols));
            self.sent.clear(); // a different size: start the client from scratch
            self.dirty = true;
        }
        let end = up.input_at + up.input.len() as u64;
        if up.input_at <= self.input_done && end > self.input_done {
            let fresh = up.input[(self.input_done - up.input_at) as usize..].to_vec();
            self.input_done = end;
            self.owe_ack = true;
            return Some(fresh);
        }
        if !up.input.is_empty() {
            self.owe_ack = true; // a resend of input we have: say so again
        }
        None
    }

    /// When the loop must wake up next (None: only when something arrives).
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        // Nobody to send to yet: just wait (the caller checks the never-came timeout).
        self.client?;
        let mut d: Option<Instant> = None;
        let mut at = |t: Instant| d = Some(d.map_or(t, |x| x.min(t)));
        if self.dirty {
            at(self.last_frame + FRAME);
        }
        if self.state > self.acked {
            at(self.last_send + self.rto());
        }
        if self.owe_ack {
            at(now);
        }
        if self.client.is_some() {
            at(self.last_send + HEARTBEAT);
        }
        d
    }

    fn diff_from(&self, base: u64) -> (u64, Vec<u8>) {
        let cur = self.parser.screen();
        match self
            .sent
            .iter()
            .find(|(n, _)| *n == base)
            .filter(|_| base > 0)
        {
            Some((_, prev)) => (base, cur.state_diff(prev)),
            None => {
                let mut full = b"\x1b[0m\x1b[H\x1b[2J".to_vec();
                full.extend(cur.state_formatted());
                (0, full)
            }
        }
    }

    /// Datagrams to send now, if any.
    pub fn outgoing(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let frame_due = self.dirty && now >= self.last_frame + FRAME;
        let resend_due = self.state > self.acked && now >= self.last_send + self.rto();
        let ended_news = self.ended && self.ended_at.is_none();
        if frame_due || ended_news {
            // A new state: the screen as it is now, as a diff from what the client has.
            self.state += 1;
            self.dirty = false;
            self.last_frame = now;
            self.sent
                .push_back((self.state, self.parser.screen().clone()));
            while self.sent.len() > 64 {
                self.sent.pop_front();
            }
            self.sent_at.push_back((self.state, now));
        } else if !resend_due && !self.owe_ack && now < self.last_send + HEARTBEAT {
            return Vec::new();
        }
        self.owe_ack = false;
        self.last_send = now;
        let (base, data) = if self.state > self.acked {
            self.diff_from(self.acked)
        } else {
            (self.state, Vec::new())
        };
        fragments(self.state, base, self.input_done, self.ended, &data)
            .into_iter()
            .map(|d| self.crypto.seal(&d.encode()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::proto::{Assembler, Crypto, Dir, Down};
    use super::*;

    fn up(have: u64, input_at: u64, input: &[u8]) -> Up {
        Up {
            have,
            input_at,
            input: input.to_vec(),
            rows: 24,
            cols: 80,
        }
    }

    /// Decode what the server sent, as the client would.
    fn receive(client: &mut Crypto, pkts: &[Vec<u8>]) -> Vec<Down> {
        pkts.iter()
            .map(|p| Down::decode(&client.open(p).unwrap().0).unwrap())
            .collect()
    }

    #[test]
    fn first_frame_is_a_full_redraw_then_diffs() {
        let key = [7u8; 32];
        let mut client = Crypto::new(&key, Dir::ToServer);
        let mut s = State::new(key, 24, 80);
        s.parser.process(b"hello");
        let t = Instant::now();
        let first = receive(&mut client, &s.outgoing(t));
        assert_eq!((first[0].state, first[0].base), (1, 0));
        s.receive(up(1, 0, b""), t);
        s.parser.process(b" world");
        s.dirty = true;
        let second = receive(&mut client, &s.outgoing(t + FRAME));
        assert_eq!((second[0].state, second[0].base), (2, 1));
        assert!(second[0].data.len() < 40, "a small diff, not a redraw");
    }

    #[test]
    fn lost_frames_are_replaced_by_a_diff_from_what_the_client_has() {
        let key = [7u8; 32];
        let mut client = Crypto::new(&key, Dir::ToServer);
        let mut s = State::new(key, 24, 80);
        let mut screen = vt100::Parser::new(24, 80, 0); // the client's copy
        let mut a = Assembler::default();
        let t = Instant::now();
        s.parser.process(b"x");
        for d in receive(&mut client, &s.outgoing(t)) {
            if let Some((_, _, bytes)) = a.add(&d) {
                screen.process(&bytes); // state 1: delivered
            }
        }
        s.receive(up(1, 0, b""), t);
        for (i, text) in [b"a", b"b", b"c"].iter().enumerate() {
            s.parser.process(*text);
            s.dirty = true;
            s.outgoing(t + FRAME * (i as u32 + 1)); // states 2, 3, 4: all lost
        }
        let resent = receive(&mut client, &s.outgoing(t + Duration::from_secs(2)));
        assert_eq!((resent[0].state, resent[0].base), (4, 1));
        for d in &resent {
            if let Some((_, _, bytes)) = a.add(d) {
                screen.process(&bytes);
            }
        }
        assert_eq!(screen.screen().contents().trim(), "xabc");
    }

    #[test]
    fn terminal_queries_are_answered_with_the_right_cursor() {
        let mut p = vt100::Parser::new(24, 80, 0);
        let mut q = Queries::default();
        let mut answers = Vec::new();
        let mut run = |data: &[u8], p: &mut vt100::Parser, answers: &mut Vec<Vec<u8>>| {
            q.split(data, |piece| match piece {
                Piece::Bytes(b) => p.process(b),
                Piece::Query(x) => answers.push(answer(x, p.screen())),
            })
        };
        run(b"abc\x1b[6nde\x1b[", &mut p, &mut answers); // a query cut off at the end
        run(b"6n\x1b[c", &mut p, &mut answers);
        assert_eq!(
            answers,
            vec![
                b"\x1b[1;4R".to_vec(),
                b"\x1b[1;6R".to_vec(),
                b"\x1b[?62;22c".to_vec()
            ]
        );
        assert_eq!(p.screen().contents().trim(), "abcde");
    }

    #[test]
    fn input_is_applied_once_even_when_resent() {
        let mut s = State::new([1u8; 32], 24, 80);
        let t = Instant::now();
        assert_eq!(s.receive(up(0, 0, b"ls"), t), Some(b"ls".to_vec()));
        assert_eq!(s.receive(up(0, 0, b"ls"), t), None); // resend
        assert_eq!(s.receive(up(0, 0, b"ls -l"), t), Some(b" -l".to_vec())); // overlap
        assert_eq!(s.receive(up(0, 9, b"x"), t), None); // a gap: wait for the rest
    }

    #[test]
    fn resize_starts_the_client_from_scratch() {
        let mut s = State::new([1u8; 32], 24, 80);
        let t = Instant::now();
        s.outgoing(t);
        s.receive(up(1, 0, b""), t);
        s.receive(
            Up {
                have: 1,
                input_at: 0,
                input: vec![],
                rows: 30,
                cols: 100,
            },
            t,
        );
        assert_eq!(s.resize, Some((30, 100)));
        let mut client = Crypto::new(&[1u8; 32], Dir::ToServer);
        let next = receive(&mut client, &s.outgoing(t + FRAME));
        assert_eq!(next[0].base, 0);
    }
}
