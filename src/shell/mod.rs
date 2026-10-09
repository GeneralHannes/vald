//! `vald sh`: a shell on another machine where typing is instant.
//!
//! Keystrokes never cross the network. You edit the line here, in this terminal, so
//! every key shows up at once. Only when you press Enter does the finished line travel
//! to the host, where one bash keeps running (over the shared ssh connection) and runs it.
//!
//! ```text
//!   this terminal                          the host
//!   ┌───────────────────────┐   one ssh    ┌────────────────┐
//!   │ line editor, history, │──line+Enter─▶│ bash, waiting  │
//!   │ prompt (all local)    │◀──output─────│ for lines      │
//!   └───────────────────────┘              └────────────────┘
//! ```
//!
//! Full-screen programs (vim, htop, less, a sudo password prompt...) need every key
//! live, so those run over a real ssh terminal instead, just for that one command.

mod editor;
mod history;
mod keys;
mod remote;

use std::io::{self, IsTerminal, Read, Write};
use std::process::Stdio;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::link::{Handle, Link, sq};
use crate::pty::{self, predict::Predict};
use crate::term::{self, Delayed, Keyboard, RawMode, cols, put};
use editor::{Editor, visible_width};
use history::History;
use keys::Key;
use remote::{BOOT, Msg, Splitter, attach, launch, load_env, setup};

/// Programs that take over the screen or read single keys.
const NEEDS_TTY: &[&str] = &[
    "vim",
    "nvim",
    "vi",
    "view",
    "nano",
    "micro",
    "hx",
    "emacs",
    "less",
    "more",
    "most",
    "man",
    "top",
    "htop",
    "btop",
    "atop",
    "iotop",
    "nvtop",
    "tmux",
    "screen",
    "zellij",
    "ssh",
    "mosh",
    "sudo",
    "su",
    "doas",
    "passwd",
    "ipython",
    "psql",
    "mysql",
    "mariadb",
    "sqlite3",
    "redis-cli",
    "mongosh",
    "watch",
    "fzf",
    "lazygit",
    "tig",
    "ranger",
    "yazi",
    "nnn",
    "mc",
    "claude",
];

/// Interpreters: interactive (need a terminal) only when started without a script.
const REPLS: &[&str] = &[
    "python", "python3", "node", "bun", "deno", "irb", "ghci", "lua", "bash", "zsh", "fish", "sh",
];

enum Ev {
    Input(Vec<u8>),
    Remote(Msg),
    /// Output of the session, from connection number `cid`.
    Bytes(u64, Vec<u8>),
    /// Connection `cid` is bridged to the session in this folder (None: not resumable).
    Attached(u64, Option<String>),
    /// The session we tried to reattach to no longer exists on the host.
    SessionGone(u64),
    /// Connection `cid` ended.
    Gone(u64),
    /// The terminal was closed (or we were told to stop): end the session and go.
    Hangup,
    /// A reconnect attempt (connection `cid`) succeeded.
    Reconnected(u64, ToBash, Handle),
    TtyDone,
}

/// Open a connection to the host and send `script` (then `then`) to its bash. A thread
/// reads the connection: it waits for the bridge's hello (session folder) and then
/// forwards the session's output as `Ev::Bytes`, tagged with `cid`.
fn connect(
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
        let mut hello: Option<Vec<u8>> = Some(Vec::new());
        while let Ok(n) = from.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let data = &chunk[..n];
            if let Some(buf) = hello.as_mut() {
                // Before the bridge's hello: \x1eS <dir>\x1e\n, or \x1eGONE\x1e\n.
                buf.extend_from_slice(data);
                let Some(end) = buf.windows(2).position(|w| w == b"\x1e\n") else {
                    continue;
                };
                let line = String::from_utf8_lossy(&buf[..end]).into_owned();
                let start = line.rfind('\x1e').map(|i| i + 1).unwrap_or(0);
                let body = &line[start..];
                if body == "GONE" {
                    deliver(Ev::SessionGone(cid));
                    return;
                }
                let dir = body
                    .strip_prefix("S ")
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(String::from);
                if !deliver(Ev::Attached(cid, dir)) {
                    return;
                }
                let rest = buf[end + 2..].to_vec();
                hello = None;
                if !rest.is_empty() && !deliver(Ev::Bytes(cid, rest)) {
                    return;
                }
                continue;
            }
            if !deliver(Ev::Bytes(cid, data.to_vec())) {
                return;
            }
        }
        deliver(Ev::Gone(cid));
    });
    Ok((to_bash, remote.handle))
}

enum Mode {
    Editing,
    Running,
    /// Waiting for completions of the word starting at this index.
    Completing(usize),
    Tty,
}

/// `~` for home, and long paths shortened like fish does: /u/l/share/fonts.
fn short_dir(dir: &str, home: &str, max: usize) -> String {
    let dir = match dir.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => dir.to_string(),
    };
    if visible_width(&dir) <= max {
        return dir;
    }
    let parts: Vec<&str> = dir.split('/').collect();
    let last = parts.len() - 1;
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i == last {
                p.to_string()
            } else {
                p.chars().take(1).collect()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Backslash-escape characters the shell would otherwise treat specially.
fn shell_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if " '\"\\()&;|<>$`*?!#[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Does this line start a program that needs a real terminal?
fn needs_tty(line: &str, extra: &[String]) -> bool {
    let Some(word) = line.split_whitespace().find(|w| !w.contains('=')) else {
        return false;
    };
    let name = word.rsplit('/').next().unwrap_or(word);
    if REPLS.contains(&name) {
        // `python` alone is a REPL; `python script.py` is not
        let mut rest = line.split_whitespace().skip_while(|w| *w != word).skip(1);
        return rest.all(|a| a.starts_with('-'));
    }
    NEEDS_TTY.contains(&name) || extra.iter().any(|e| e == name)
}

fn common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut len = first.len();
    for s in &items[1..] {
        len = first
            .bytes()
            .zip(s.bytes())
            .take(len)
            .take_while(|(a, b)| a == b)
            .count();
    }
    while !first.is_char_boundary(len) {
        len -= 1;
    }
    first[..len].to_string()
}

/// The remote bash's input; with VALD_LAG_MS set, writes arrive late on purpose.
enum ToBash {
    Now(std::fs::File),
    Late(Delayed<Vec<u8>>),
}

impl ToBash {
    fn send(&mut self, b: &[u8]) -> bool {
        match self {
            ToBash::Now(w) => w.write_all(b).and_then(|_| w.flush()).is_ok(),
            ToBash::Late(d) => d.send(b.to_vec()),
        }
    }
}

struct Session<'a> {
    link: &'a Link,
    tty_extra: &'a [String],
    /// None while disconnected; what's sent meanwhile waits in `outbox`.
    to_bash: Option<ToBash>,
    handle: Option<Handle>,
    outbox: Vec<u8>,
    /// Which connection is current; events from older ones are ignored.
    cid: u64,
    /// The session's folder on the host, if it can be resumed.
    session_dir: Option<String>,
    /// How many bytes of session output we've had: where a reattach resumes.
    offset: u64,
    splitter: Splitter,
    /// We asked the session to end and are waiting for it to say so.
    exiting: bool,
    mode: Mode,
    ed: Editor,
    history: History,
    pending: Vec<u8>,
    /// Typed while a command ran; replayed at the next prompt.
    ahead: Vec<u8>,
    /// Keys left over from a burst that contained Enter (a paste, say).
    queued: Vec<Key>,
    completions: Vec<u8>,
    pid: String,
    home: String,
    dir: String,
    /// Has the remote bash finished starting up (its first marker)?
    greeted: bool,
    code: i32,
    prompt: String,
    prompt_width: usize,
    cols_sent: usize,
    last_out: u8,
    keyboard: Keyboard,
    predict: Predict,
    tx: Sender<Ev>,
    raw: Option<RawMode>,
}

impl Session<'_> {
    fn update_prompt(&mut self) {
        let dir = short_dir(&self.dir, &self.home, cols() / 3);
        let colour = if self.code == 0 { 32 } else { 31 };
        self.prompt = format!(
            "\x1b[35m{}\x1b[0m \x1b[1;34m{dir}\x1b[0m \x1b[{colour}m❯\x1b[0m ",
            self.link.host.name
        );
        self.prompt_width = visible_width(&self.prompt);
    }

    fn redraw(&mut self) {
        let s = self.ed.render(&self.prompt, cols());
        put(&s);
    }

    /// Print remote output. Raw mode turns off the terminal's "\n → \r\n", so add the \r.
    fn print_output(&mut self, bytes: &[u8]) {
        let mut out = Vec::with_capacity(bytes.len() + 32);
        for &b in bytes {
            if b == b'\n' && self.last_out != b'\r' {
                out.push(b'\r');
            }
            out.push(b);
            self.last_out = b;
        }
        let mut so = io::stdout().lock();
        let _ = so.write_all(&out);
        let _ = so.flush();
    }

    /// Send to the session; while disconnected it waits for the reconnect. Always true:
    /// a broken connection shows up as `Ev::Gone`, which starts the reconnect.
    fn send(&mut self, text: &str) -> bool {
        let sent = self
            .to_bash
            .as_mut()
            .is_some_and(|t| t.send(text.as_bytes()));
        if !sent {
            self.outbox.extend_from_slice(text.as_bytes());
        }
        true
    }

    /// Print a dim note above the line being edited.
    fn note(&mut self, text: &str) {
        let s = self.ed.erase();
        put(&format!("{s}\x1b[2m{text}\x1b[0m\r\n"));
        self.last_out = b'\n';
        if matches!(self.mode, Mode::Editing) {
            self.redraw();
        }
    }

    /// End the session for real: tell its shell to exit, then wait for it to say so.
    fn finish(&mut self) -> bool {
        if self.session_dir.is_none() || self.to_bash.is_none() {
            if self.session_dir.is_some() {
                put(&format!(
                    "\x1b[2m(the session stays on {} until vald reconnects to it)\x1b[0m\r\n",
                    self.link.host.name
                ));
            }
            return false;
        }
        self.exiting = true;
        self.mode = Mode::Running;
        self.send("exit\n")
    }

    fn reconnect(&mut self) {
        let Some(dir) = self.session_dir.clone() else {
            return;
        };
        self.cid += 1;
        let (cid, offset, tx, link) = (self.cid, self.offset, self.tx.clone(), self.link.clone());
        thread::spawn(move || {
            let waits = [0u64, 250, 500, 1000, 2000, 3000, 5000];
            for i in 0.. {
                thread::sleep(Duration::from_millis(waits[i.min(waits.len() - 1)]));
                let script = attach(&dir, offset);
                if let Ok((to, handle)) = connect(&link, &script, "", cid, tx.clone()) {
                    let _ = tx.send(Ev::Reconnected(cid, to, handle));
                    return;
                }
            }
        });
    }

    /// The session ended on the host (reboot, killed): start a fresh one.
    fn relaunch(&mut self) -> bool {
        self.cid += 1;
        self.splitter = Splitter::default();
        self.offset = 0;
        self.greeted = false;
        self.session_dir = None;
        self.dir = "~".into();
        self.pid.clear();
        match connect(
            self.link,
            &launch(),
            &format!("export COLUMNS={}\n{}", cols(), setup()),
            self.cid,
            self.tx.clone(),
        ) {
            Ok((to, handle)) => {
                self.to_bash = Some(to);
                self.handle = Some(handle);
                self.mode = Mode::Editing;
                self.update_prompt();
                self.redraw();
                true
            }
            Err(_) => {
                put("\x1b[2mcould not start a new session\x1b[0m\r\n");
                false
            }
        }
    }

    /// Typed bytes while editing. Returns false to end the session.
    fn typed(&mut self, bytes: &[u8]) -> bool {
        self.pending.extend_from_slice(bytes);
        let keys = keys::parse(&mut self.pending);
        self.handle(keys)
    }

    fn handle(&mut self, keys: Vec<Key>) -> bool {
        let mut keys = keys.into_iter();
        while let Some(key) = keys.next() {
            if !matches!(key, Key::Up | Key::Down | Key::Ctrl('p') | Key::Ctrl('n')) {
                self.ed.stop_browsing();
            }
            match key {
                Key::Char(c) => {
                    if let Some(echo) = self.ed.insert(c, self.prompt_width, cols()) {
                        put(&echo); // the common case: one character, no redraw
                        continue;
                    }
                }
                Key::Back => self.ed.back(),
                Key::Del => self.ed.delete(),
                Key::Left | Key::Ctrl('b') => self.ed.left(),
                Key::Right | Key::Ctrl('f') => self.ed.right(),
                Key::WordLeft => self.ed.word_left(),
                Key::WordRight => self.ed.word_right(),
                Key::Home | Key::Ctrl('a') => self.ed.cur = 0,
                Key::End | Key::Ctrl('e') => self.ed.cur = self.ed.buf.len(),
                Key::Up | Key::Ctrl('p') => self.ed.history_move(true),
                Key::Down | Key::Ctrl('n') => self.ed.history_move(false),
                Key::Ctrl('u') => self.ed.delete_to_start(),
                Key::Ctrl('k') => self.ed.delete_to_end(),
                Key::Ctrl('w') => self.ed.delete_word(),
                Key::Ctrl('l') => {
                    put("\x1b[H\x1b[2J");
                    self.ed.reset_cursor();
                }
                Key::Ctrl('c') => {
                    let s = self.ed.finish(self.prompt_width, cols());
                    put(&format!("\x1b[2m^C\x1b[0m{s}"));
                    self.ed.set("");
                }
                Key::Ctrl('d') if self.ed.is_empty() => {
                    put("\r\n");
                    return self.finish();
                }
                Key::Ctrl('d') => self.ed.delete(),
                Key::Tab => {
                    self.complete();
                    if matches!(self.mode, Mode::Completing(_)) {
                        self.queued.extend(keys);
                        return true;
                    }
                    continue;
                }
                Key::Enter => {
                    let line = self.ed.text();
                    let s = self.ed.finish(self.prompt_width, cols());
                    put(&s);
                    self.ed.set("");
                    if !self.submit(line) {
                        return false;
                    }
                    if !matches!(self.mode, Mode::Editing) {
                        self.queued.extend(keys); // held until the command is done
                        return true;
                    }
                }
                _ => continue,
            }
            self.redraw();
        }
        true
    }

    /// Send a finished line to the host. Returns false to end the session.
    fn submit(&mut self, line: String) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.redraw();
            return true;
        }
        if trimmed == "exit" || trimmed == "logout" {
            return self.finish();
        }
        let line = line.trim_end().to_string();
        self.ed.remember(&line);
        self.history.append(&line);
        self.last_out = b'\n';

        if needs_tty(trimmed, self.tty_extra) {
            self.run_tty(trimmed.to_string());
            return true;
        }
        let mut msg = String::new();
        let cols = cols();
        if cols != self.cols_sent {
            msg += &format!("export COLUMNS={cols}\n");
            self.cols_sent = cols;
        }
        // eval runs the line in the long-lived bash, so `cd` and `export` stick.
        // </dev/null keeps a command from swallowing the lines we send after it.
        msg += &format!(
            "eval {} </dev/null\nprintf '\\036%d %s\\036\\n' \"$?\" \"$PWD\"\n",
            sq(&line)
        );
        if !self.send(&msg) {
            return false;
        }
        self.mode = Mode::Running;
        true
    }

    /// Run one command in a real terminal (with predictive echo), then come back.
    fn run_tty(&mut self, line: String) {
        // Same saved login environment as the line-mode bash: no login-shell startup cost.
        let inner = format!("{}; cd {} 2>/dev/null; {line}", load_env(), sq(&self.dir));
        let script = format!("exec bash --noprofile --norc -c {}", sq(&inner));
        // The full-terminal runner owns the keyboard and terminal mode until it's done.
        self.keyboard.pause();
        self.raw = None;
        let result = pty::run(self.link, Some(&script), self.predict);
        self.raw = RawMode::on().ok();
        match result {
            Ok(done) => self.ahead.extend_from_slice(&done.leftover),
            Err(e) => put(&format!("vald: {e:#}\r\n")),
        }
        self.mode = Mode::Tty;
        let _ = self.tx.send(Ev::TtyDone);
        self.keyboard.resume();
    }

    /// Ctrl-C while a command runs: interrupt bash's children on the host.
    fn interrupt(&self) {
        let mut cmd = self
            .link
            .script(&[], &format!("pkill -INT -P {}", self.pid));
        thread::spawn(move || {
            let _ = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }

    /// Tab: ask the host's bash what the word under the cursor could be.
    fn complete(&mut self) {
        let (start, word) = self.ed.current_word();
        let first = if self.ed.is_command_position(start) {
            1
        } else {
            0
        };
        if self.send(&format!("__vald_complete {} {first}\n", sq(&word))) {
            self.completions.clear();
            self.mode = Mode::Completing(start);
        }
    }

    fn completed(&mut self, start: usize) {
        let text = String::from_utf8_lossy(&self.completions).into_owned();
        let found: Vec<String> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        let (_, word) = self.ed.current_word();
        self.mode = Mode::Editing;
        match found.len() {
            0 => put("\x07"),
            1 => {
                let one = &found[0];
                let space = if one.ends_with('/') { "" } else { " " };
                self.ed
                    .replace(start, &format!("{}{space}", shell_escape(one)));
            }
            _ => {
                let common = common_prefix(&found);
                if common.len() > word.len() {
                    self.ed.replace(start, &shell_escape(&common));
                } else {
                    self.list(&found);
                }
            }
        }
        self.redraw();
    }

    /// Show completion candidates in columns under the line, like bash does.
    fn list(&mut self, found: &[String]) {
        let names: Vec<&str> = found
            .iter()
            .map(|f| {
                let trimmed = f.trim_end_matches('/');
                let cut = trimmed.rfind('/').map(|i| i + 1).unwrap_or(0);
                &f[cut..]
            })
            .collect();
        let shown = &names[..names.len().min(120)];
        let w = shown.iter().map(|n| visible_width(n)).max().unwrap_or(0) + 2;
        let per_row = (cols() / w).max(1);
        let mut s = self.ed.finish(self.prompt_width, cols());
        for (i, n) in shown.iter().enumerate() {
            let pad = w - visible_width(n);
            s += n;
            if (i + 1) % per_row == 0 || i + 1 == shown.len() {
                s += "\r\n";
            } else {
                s += &" ".repeat(pad);
            }
        }
        if names.len() > shown.len() {
            s += &format!("\x1b[2m…and {} more\x1b[0m\r\n", names.len() - shown.len());
        }
        put(&s);
    }

    /// Back at the prompt after a command (or at the very start).
    fn ready(&mut self) -> bool {
        if self.last_out != b'\n' {
            put("\x1b[2m⏎\x1b[0m\r\n"); // the output didn't end its last line
            self.last_out = b'\n';
        }
        self.mode = Mode::Editing;
        self.update_prompt();
        self.ed.reset_cursor();
        self.redraw();
        self.replay()
    }

    /// Feed in whatever was typed while we were busy.
    fn replay(&mut self) -> bool {
        let queued = std::mem::take(&mut self.queued);
        if !self.handle(queued) {
            return false;
        }
        if !matches!(self.mode, Mode::Editing) {
            return true;
        }
        let ahead = std::mem::take(&mut self.ahead);
        self.typed(&ahead)
    }

    fn event(&mut self, ev: Ev) -> bool {
        match ev {
            Ev::Bytes(cid, data) => {
                if cid != self.cid {
                    return true;
                }
                self.offset += data.len() as u64;
                for msg in self.splitter.feed(&data) {
                    if !self.event(Ev::Remote(msg)) {
                        return false;
                    }
                }
                true
            }
            Ev::Attached(cid, dir) => {
                if cid == self.cid {
                    if self.cid > 0 && dir.is_some() {
                        self.note(&format!("reconnected to {}", self.link.host.name));
                    }
                    self.session_dir = dir;
                }
                true
            }
            Ev::Reconnected(cid, to, handle) => {
                if cid != self.cid {
                    handle.end();
                    return true;
                }
                let mut to = to;
                if !self.outbox.is_empty() {
                    let waiting = std::mem::take(&mut self.outbox);
                    to.send(&waiting);
                }
                self.to_bash = Some(to);
                self.handle = Some(handle);
                true
            }
            Ev::SessionGone(cid) => {
                if cid != self.cid {
                    return true;
                }
                self.note(&format!(
                    "the session on {} has ended; starting a new one",
                    self.link.host.name
                ));
                self.outbox.clear();
                self.relaunch()
            }
            Ev::Gone(cid) => {
                if cid != self.cid {
                    return true;
                }
                self.to_bash = None;
                if let Some(h) = self.handle.take() {
                    h.end();
                }
                if self.exiting || self.session_dir.is_none() {
                    put(&format!(
                        "\r\n\x1b[2mconnection to {} closed\x1b[0m\r\n",
                        self.link.host.name
                    ));
                    return false;
                }
                self.note(&format!(
                    "connection to {} lost; reconnecting… (your typing is kept)",
                    self.link.host.name
                ));
                self.reconnect();
                true
            }
            Ev::Remote(Msg::Exit) => false,
            Ev::Hangup => {
                // Closing the window means "done": don't leave the shell running on the host.
                if self.session_dir.is_some()
                    && let Some(t) = self.to_bash.as_mut()
                {
                    t.send(b"exit\n");
                }
                false
            }
            Ev::Input(bytes) => match self.mode {
                Mode::Editing => self.typed(&bytes),
                Mode::Running if bytes.contains(&3) => {
                    self.ahead.clear();
                    self.queued.clear();
                    self.interrupt();
                    true
                }
                _ => {
                    self.ahead.extend_from_slice(&bytes);
                    true
                }
            },
            Ev::Remote(Msg::Out(bytes)) => {
                match self.mode {
                    Mode::Completing(_) => self.completions.extend_from_slice(&bytes),
                    Mode::Editing => {
                        // Something printed on its own (a background job): show it above the line.
                        let s = self.ed.erase();
                        put(&s);
                        self.print_output(&bytes);
                        if self.last_out != b'\n' {
                            put("\r\n");
                            self.last_out = b'\n';
                        }
                        self.redraw();
                    }
                    _ => self.print_output(&bytes),
                }
                true
            }
            Ev::Remote(Msg::Init { pid, home }) => {
                self.pid = pid;
                self.home = home;
                true
            }
            Ev::Remote(Msg::Done { dir, .. }) if !self.greeted => {
                // The remote bash's hello: now we know the real directory.
                self.greeted = true;
                self.dir = dir;
                if matches!(self.mode, Mode::Editing) {
                    self.update_prompt();
                    self.redraw();
                }
                true
            }
            Ev::Remote(Msg::Done { code, dir }) => {
                self.code = code;
                self.dir = dir;
                self.ready()
            }
            Ev::Remote(Msg::Completed) => match self.mode {
                Mode::Completing(start) => {
                    self.completed(start);
                    self.replay()
                }
                _ => true,
            },
            Ev::TtyDone => {
                self.last_out = b'\n';
                self.ready()
            }
        }
    }
}

pub fn run(link: &Link, tty_extra: &[String], predict: Predict) -> Result<i32> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("`vald sh` needs a terminal; use `vald run` in scripts");
    }

    // A session on the host, reachable again if the connection drops (see remote::LAUNCH).
    // Through the shared connection's socket when it's up; otherwise ssh, which opens it.
    let (tx, rx) = mpsc::channel();
    let cols_now = cols();
    let (to_bash, handle) = connect(
        link,
        &launch(),
        &format!("export COLUMNS={cols_now}\n{}", setup()),
        0,
        tx.clone(),
    )
    .context("starting ssh")?;
    let tx_keys = tx.clone();
    let keyboard = Keyboard::spawn(move |b| tx_keys.send(Ev::Input(b)).is_ok());
    let tx_hup = tx.clone();
    term::on_hangup_or_term(move || {
        let _ = tx_hup.send(Ev::Hangup);
    });

    let raw = RawMode::on()?;

    let history = History::for_host(&link.host.name);
    let mut ed = Editor::default();
    ed.load_history(history.load());
    let mut s = Session {
        link,
        tty_extra,
        to_bash: Some(to_bash),
        handle: Some(handle),
        outbox: Vec::new(),
        cid: 0,
        session_dir: None,
        offset: 0,
        splitter: Splitter::default(),
        exiting: false,
        mode: Mode::Editing,
        ed,
        history,
        pending: Vec::new(),
        ahead: Vec::new(),
        queued: Vec::new(),
        completions: Vec::new(),
        pid: String::new(),
        home: String::new(),
        // The remote bash starts in your home directory, so the prompt can show up
        // before it says hello; anything typed meanwhile queues behind its setup.
        dir: "~".into(),
        greeted: false,
        code: 0,
        prompt: String::new(),
        prompt_width: 0,
        cols_sent: cols_now,
        last_out: b'\n',
        keyboard,
        predict,
        tx,
        raw: Some(raw),
    };
    s.update_prompt();
    s.redraw();

    for ev in rx {
        if !s.event(ev) {
            break;
        }
    }

    let handle = s.handle.take();
    drop(s); // restores the terminal, closes the bridge's input
    if let Some(h) = handle {
        h.end();
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tty_detection() {
        assert!(needs_tty("vim notes.txt", &[]));
        assert!(needs_tty("EDITOR=x /usr/bin/htop", &[]));
        assert!(needs_tty("k9s", &["k9s".into()]));
        assert!(!needs_tty("ls -la", &[]));
        assert!(needs_tty("python3", &[]));
        assert!(!needs_tty("python3 build.py", &[]));
        assert!(!needs_tty("bun run dev", &[]));
        assert!(!needs_tty("", &[]));
    }

    #[test]
    fn prompt_dir() {
        assert_eq!(short_dir("/home/me/src", "/home/me", 40), "~/src");
        assert_eq!(short_dir("/home/meow", "/home/me", 40), "/home/meow");
        assert_eq!(
            short_dir("/usr/local/share/fonts", "/home/me", 10),
            "/u/l/s/fonts"
        );
    }

    #[test]
    fn escaping_for_completion() {
        assert_eq!(shell_escape("My Doc (1).txt"), r"My\ Doc\ \(1\).txt");
    }

    #[test]
    fn prefix_of_candidates() {
        let v = vec!["src/main.rs".to_string(), "src/mod.rs".to_string()];
        assert_eq!(common_prefix(&v), "src/m");
        assert_eq!(common_prefix(&["é1".into(), "é2".into()]), "é");
    }
}
