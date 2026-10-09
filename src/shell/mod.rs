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
use std::process::{ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::link::{Link, sq};
use editor::{Editor, visible_width};
use history::History;
use keys::Key;
use remote::{BOOT, Msg, SETUP, Splitter};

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
    RemoteGone,
    TtyDone,
}

enum Mode {
    Starting,
    Editing,
    Running,
    /// Waiting for completions of the word starting at this index.
    Completing(usize),
    Tty,
}

/// Raw mode: keys arrive one by one, the terminal echoes nothing (we draw everything),
/// and Ctrl-C is just a byte. Dropping this restores the terminal.
struct RawMode;

impl RawMode {
    fn on() -> Result<RawMode> {
        crossterm::terminal::enable_raw_mode().context("switching the terminal to raw mode")?;
        Ok(RawMode)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn cols() -> usize {
    crossterm::terminal::size()
        .map(|(c, _)| c as usize)
        .unwrap_or(80)
}

fn put(s: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

/// While a full-screen command runs, Ctrl-C / Ctrl-Z / Ctrl-\ belong to it, not to us.
/// A do-nothing handler (rather than "ignore") is reset to default in child processes.
fn shield_signals() {
    extern "C" fn nothing(_: libc::c_int) {}
    let handler = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGQUIT, handler);
        libc::signal(libc::SIGTSTP, handler);
    }
}

/// Reads the keyboard on its own thread. Pausable: while a full-screen command owns the
/// terminal we must not steal its keys, so we only read once poll() says there's input
/// and we aren't paused.
fn spawn_keyboard(tx: Sender<Ev>, paused: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            if paused.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            let mut pfd = libc::pollfd {
                fd: 0,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, 25) };
            if ready <= 0 || paused.load(Ordering::SeqCst) {
                continue;
            }
            let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 || tx.send(Ev::Input(buf[..n as usize].to_vec())).is_err() {
                break;
            }
        }
    });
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

struct Session<'a> {
    link: &'a Link,
    tty_extra: &'a [String],
    to_bash: ChildStdin,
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
    code: i32,
    prompt: String,
    prompt_width: usize,
    cols_sent: usize,
    last_out: u8,
    paused: Arc<AtomicBool>,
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

    fn send(&mut self, text: &str) -> bool {
        self.to_bash
            .write_all(text.as_bytes())
            .and_then(|_| self.to_bash.flush())
            .is_ok()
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
                    return false;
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
            return false;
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

    /// Run one command over a real terminal, then come back to line mode.
    fn run_tty(&mut self, line: String) {
        let inner = format!("cd {} 2>/dev/null; {line}", sq(&self.dir));
        let script = format!("exec \"$SHELL\" -lc {}", sq(&inner));
        let mut cmd = self.link.script(&["-t", "-q"], &script);
        // The child gets the real terminal, in normal mode; our keyboard reader steps aside.
        self.paused.store(true, Ordering::SeqCst);
        self.raw = None;
        match cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(mut child) => {
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let _ = child.wait();
                    let _ = tx.send(Ev::TtyDone);
                });
                self.mode = Mode::Tty;
            }
            Err(e) => {
                self.raw = RawMode::on().ok();
                self.paused.store(false, Ordering::SeqCst);
                put(&format!("vald: could not start ssh: {e}\r\n"));
                self.redraw();
            }
        }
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
            Ev::Input(bytes) => match self.mode {
                Mode::Editing => self.typed(&bytes),
                Mode::Running if bytes.contains(&3) => {
                    self.ahead.clear();
                    self.queued.clear();
                    self.interrupt();
                    true
                }
                Mode::Tty => true, // the child reads the terminal itself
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
                self.raw = RawMode::on().ok();
                self.paused.store(false, Ordering::SeqCst);
                self.last_out = b'\n';
                self.ready()
            }
            Ev::RemoteGone => {
                put(&format!(
                    "\r\n\x1b[2mconnection to {} closed\x1b[0m\r\n",
                    self.link.host.name
                ));
                false
            }
        }
    }
}

pub fn run(link: &Link, tty_extra: &[String]) -> Result<i32> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("`vald sh` needs a terminal; use `vald run` in scripts");
    }

    // One bash on the host, reading our lines. -T: no remote terminal needed.
    let mut child = link
        .script(&["-T"], BOOT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting ssh")?;
    let mut to_bash = child.stdin.take().unwrap();
    let from_bash = child.stdout.take().unwrap();
    let cols_now = cols();
    to_bash.write_all(format!("export COLUMNS={cols_now}\n{SETUP}").as_bytes())?;

    let (tx, rx) = mpsc::channel();
    let tx_remote = tx.clone();
    thread::spawn(move || {
        let mut from_bash = from_bash;
        let mut splitter = Splitter::default();
        let mut chunk = [0u8; 16384];
        while let Ok(n) = from_bash.read(&mut chunk) {
            if n == 0 {
                break;
            }
            for msg in splitter.feed(&chunk[..n]) {
                if tx_remote.send(Ev::Remote(msg)).is_err() {
                    return;
                }
            }
        }
        let _ = tx_remote.send(Ev::RemoteGone);
    });
    let paused = Arc::new(AtomicBool::new(false));
    spawn_keyboard(tx.clone(), paused.clone());
    shield_signals();

    let raw = RawMode::on()?;
    put(&format!(
        "\x1b[2mconnecting to {}…\x1b[0m\r\n",
        link.host.name
    ));

    let history = History::for_host(&link.host.name);
    let mut ed = Editor::default();
    ed.load_history(history.load());
    let mut s = Session {
        link,
        tty_extra,
        to_bash,
        mode: Mode::Starting,
        ed,
        history,
        pending: Vec::new(),
        ahead: Vec::new(),
        queued: Vec::new(),
        completions: Vec::new(),
        pid: String::new(),
        home: String::new(),
        dir: String::new(),
        code: 0,
        prompt: String::new(),
        prompt_width: 0,
        cols_sent: cols_now,
        last_out: b'\n',
        paused,
        tx,
        raw: Some(raw),
    };

    for ev in rx {
        if !s.event(ev) {
            break;
        }
    }

    drop(s); // restores the terminal, closes bash's input so it exits
    let _ = child.kill();
    let _ = child.wait();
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
