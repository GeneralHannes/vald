//! Full-terminal mode with predictive echo: instant typing in any program, vim included.
//!
//! ```text
//!  keyboard ──▶ vald ──────────────▶ ssh -t (in a local pty) ──▶ the host
//!               │  guess, draw now                                  │
//!  terminal ◀───┴── real output, passed straight through ◀──────────┘
//!                   + a copy fed to a terminal emulator (vt100)
//! ```
//!
//! The remote output goes to your terminal untouched, so colours, mouse, scrollback,
//! titles and the rest all work. Alongside, vald keeps its own copy of the screen so it
//! knows where the cursor is and what each cell holds. Guesses (see `predict`) are drawn
//! on top; just before the next real output is passed through, the cells they covered
//! are put back exactly as the real screen has them.

pub(crate) mod ground;
pub mod predict;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::link::Link;
use crate::term::{self, Delayed, Keyboard, RawMode};
use ground::Ground;
use predict::{Predict, Predictor};

/// Where typed keys go: straight to the pty, or through a delay.
type KeySink = Box<dyn Fn(&[u8]) -> bool>;

enum Ev {
    Key(Vec<u8>),
    Out(Vec<u8>),
    Resize,
    Closed,
}

/// Where the SIGWINCH handler writes, or -1. A signal handler may only do very little;
/// writing one byte to a pipe is the classic safe way to hand the news to a thread.
static WINCH_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_winch(_: libc::c_int) {
    let fd = WINCH_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        unsafe { libc::write(fd, b"w".as_ptr().cast(), 1) };
    }
}

/// Turns window-size changes into `Ev::Resize`. Dropping it stops listening.
pub(crate) struct Winch {
    write: libc::c_int,
}

impl Winch {
    pub(crate) fn listen(on_resize: impl Fn() -> bool + Send + 'static) -> Winch {
        let mut fds = [0; 2];
        unsafe { libc::pipe(fds.as_mut_ptr()) };
        let (read, write) = (fds[0], fds[1]);
        WINCH_FD.store(write, Ordering::SeqCst);
        let handler = on_winch as extern "C" fn(libc::c_int) as libc::sighandler_t;
        unsafe { libc::signal(libc::SIGWINCH, handler) };
        thread::spawn(move || {
            let mut b = [0u8; 64];
            while unsafe { libc::read(read, b.as_mut_ptr().cast(), b.len()) } > 0 {
                if !on_resize() {
                    break;
                }
            }
            unsafe { libc::close(read) };
        });
        Winch { write }
    }
}

impl Drop for Winch {
    fn drop(&mut self) {
        unsafe { libc::signal(libc::SIGWINCH, libc::SIG_DFL) };
        WINCH_FD.store(-1, Ordering::SeqCst);
        unsafe { libc::close(self.write) };
    }
}

pub(crate) fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn same(a: &libc::winsize, b: &libc::winsize) -> bool {
    (a.ws_col, a.ws_row, a.ws_xpixel, a.ws_ypixel) == (b.ws_col, b.ws_row, b.ws_xpixel, b.ws_ypixel)
}

/// Start `cmd` with a fresh pseudo-terminal as its controlling terminal.
/// Returns the child and our end (the "master") of the pty.
pub(crate) fn spawn_in_pty(mut cmd: Command, mut ws: libc::winsize) -> Result<(Child, File)> {
    let (mut master, mut slave) = (0, 0);
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut ws,
        )
    };
    if rc != 0 {
        bail!("openpty failed: {}", std::io::Error::last_os_error());
    }
    unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    unsafe {
        cmd.pre_exec(|| {
            // A new session whose controlling terminal is the pty (now on fd 0).
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().context("starting ssh")?;
    drop(cmd); // closes our copies of the slave
    Ok((child, unsafe { File::from_raw_fd(master) }))
}

/// SGR codes for a colour; `base` is 30 for foreground, 40 for background.
fn colour(c: vt100::Color, base: u8, out: &mut String) {
    use std::fmt::Write;
    let _ = match c {
        vt100::Color::Default => write!(out, ";{}", base + 9),
        vt100::Color::Idx(n) if n < 8 => write!(out, ";{}", base + n),
        vt100::Color::Idx(n) if n < 16 => write!(out, ";{}", base + 60 + n - 8),
        vt100::Color::Idx(n) => write!(out, ";{};5;{n}", base + 8),
        vt100::Color::Rgb(r, g, b) => write!(out, ";{};2;{r};{g};{b}", base + 8),
    };
}

/// The escape codes + text that draw one cell exactly as the real screen has it.
pub(crate) fn cell_bytes(screen: &vt100::Screen, row: u16, col: u16) -> String {
    let mut s = format!("\x1b[{};{}H", row + 1, col + 1);
    let Some(cell) = screen.cell(row, col) else {
        return s;
    };
    s += &sgr(cell);
    let text = cell.contents();
    s += if text.is_empty() { " " } else { text };
    s
}

/// The SGR escape that sets up exactly this cell's look.
fn sgr(cell: &vt100::Cell) -> String {
    let mut sgr = String::from("\x1b[0");
    if cell.bold() {
        sgr += ";1";
    }
    if cell.dim() {
        sgr += ";2";
    }
    if cell.italic() {
        sgr += ";3";
    }
    if cell.underline() {
        sgr += ";4";
    }
    if cell.inverse() {
        sgr += ";7";
    }
    colour(cell.fgcolor(), 30, &mut sgr);
    colour(cell.bgcolor(), 40, &mut sgr);
    sgr + "m"
}

/// What's drawn on top of the real screen right now.
#[derive(Default)]
pub(crate) struct Overlay {
    cells: Vec<(u16, u16)>,
    /// We moved the cursor away from where the real screen has it.
    moved: bool,
}

impl Overlay {
    /// Put the covered cells back, then the cursor and pen where the real screen has them.
    pub(crate) fn erase(&mut self, screen: &vt100::Screen, out: &mut Vec<u8>) {
        if self.cells.is_empty() && !self.moved {
            return;
        }
        for (r, c) in self.cells.drain(..) {
            out.extend(cell_bytes(screen, r, c).as_bytes());
        }
        self.moved = false;
        out.extend(screen.attributes_formatted());
        let (r, c) = screen.cursor_position();
        let _ = write!(out, "\x1b[{};{}H", r + 1, c + 1);
    }

    pub(crate) fn draw(
        &mut self,
        guesses: &[(u16, u16, char)],
        cursor: Option<(u16, u16)>,
        screen: &vt100::Screen,
        out: &mut Vec<u8>,
    ) {
        if guesses.is_empty() && cursor.is_none() {
            return;
        }
        for &(r, c, ch) in guesses {
            // Look like the text it continues: the cell to the left (or the cell itself
            // at the start of a line), not whatever the program last drew elsewhere.
            let like = screen
                .cell(r, c.saturating_sub(1))
                .or_else(|| screen.cell(r, c));
            let look = like.map(sgr).unwrap_or_else(|| "\x1b[0m".into());
            let _ = write!(out, "\x1b[{};{}H{look}{ch}", r + 1, c + 1);
            self.cells.push((r, c));
        }
        out.extend(screen.attributes_formatted()); // the program's own pen, as it left it
        // The cursor goes where our guesses put it, or back where the real one is.
        let (r, c) = cursor.unwrap_or_else(|| screen.cursor_position());
        let _ = write!(out, "\x1b[{};{}H", r + 1, c + 1);
        self.moved = true;
    }
}

/// Put the terminal back in a sane state if the program on the other side didn't
/// (say the connection dropped while vim was open).
pub(crate) fn tidy(screen: &vt100::Screen) {
    let mut s =
        String::from("\x1b[0m\x1b[?25h\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l");
    if screen.alternate_screen() {
        s += "\x1b[?1049l";
    }
    term::put(&s);
}

/// How a full-terminal session ended.
pub struct Finished {
    pub code: i32,
    /// Keys typed after the program on the other side had already exited. In a real
    /// terminal these would wait for whatever runs next, so we hand them back.
    pub leftover: Vec<u8>,
}

/// Run `script` on the host (or a login shell if None) in a real terminal, with
/// predictive echo.
pub fn run(link: &Link, script: Option<&str>, mode: Predict) -> Result<Finished> {
    let window = term::window();
    let (cols, rows) = (window.ws_col, window.ws_row);
    let cmd = match (script, link.is_local()) {
        (Some(s), _) => link.script(&["-t", "-q"], s),
        (None, true) => Command::new(std::env::var("SHELL").unwrap_or_else(|_| "sh".into())),
        (None, false) => link.ssh(&["-t", "-q"]),
    };
    let (mut child, master) = spawn_in_pty(cmd, window)?;
    let to_pty = master.try_clone()?;
    let mut from_pty = master.try_clone()?;
    let lag = term::lag();

    let (tx, rx) = mpsc::channel();
    let ended = Arc::new(AtomicBool::new(false));
    let ended_reader = ended.clone();
    // Output from the other side (optionally held back to simulate a slow network).
    let tx_out = tx.clone();
    let deliver_out = lag.map(|d| {
        let t = tx_out.clone();
        Delayed::new(d, move |bytes| t.send(Ev::Out(bytes)).is_ok())
    });
    thread::spawn(move || {
        let mut buf = [0u8; 16384];
        loop {
            match from_pty.read(&mut buf) {
                Ok(0) | Err(_) => {
                    ended_reader.store(true, Ordering::SeqCst);
                    break;
                }
                Ok(n) => {
                    let bytes = buf[..n].to_vec();
                    let sent = match &deliver_out {
                        Some(d) => d.send(bytes),
                        None => tx_out.send(Ev::Out(bytes)).is_ok(),
                    };
                    if !sent {
                        return;
                    }
                }
            }
        }
        if let Some(d) = lag {
            thread::sleep(d + Duration::from_millis(20)); // let delayed output drain first
        }
        let _ = tx_out.send(Ev::Closed);
    });
    let tx_keys = tx.clone();
    let keyboard = Keyboard::spawn(move |bytes| tx_keys.send(Ev::Key(bytes)).is_ok());
    // Keys to the other side (optionally delayed too).
    let send_keys: KeySink = match lag {
        Some(d) => {
            let mut w = to_pty.try_clone()?;
            let delayed = Delayed::new(d, move |b: Vec<u8>| w.write_all(&b).is_ok());
            Box::new(move |b| delayed.send(b.to_vec()))
        }
        None => Box::new(move |b| (&to_pty).write_all(b).is_ok()),
    };

    let tx_winch = tx.clone();
    let winch = Winch::listen(move || tx_winch.send(Ev::Resize).is_ok());
    // A resize while we were starting (a new window still settling on its size, a laptop
    // screen vs. an external one) came before anyone was listening: look once more now.
    if !same(&term::window(), &window) {
        let _ = tx.send(Ev::Resize);
    }
    let raw = RawMode::on()?;
    let mut parser = vt100::Parser::new(rows, cols, 0);
    let mut ground = Ground::default();
    let mut predictor = Predictor::new(mode);
    let mut overlay = Overlay::default();
    let mut size = window;
    let mut leftover = Vec::new();

    loop {
        // Sleep until something happens. Only unconfirmed guesses need a clock (to
        // expire them); otherwise an idle session wakes up for nothing.
        let ev = if predictor.pending() {
            rx.recv_timeout(Duration::from_millis(40))
        } else {
            rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let now = Instant::now();
        let mut out = Vec::new();
        match ev {
            Ok(Ev::Key(bytes)) => {
                if ended.load(Ordering::SeqCst) {
                    leftover.extend_from_slice(&bytes);
                    continue;
                }
                if !send_keys(&bytes) {
                    break;
                }
                predictor.typed(&bytes, parser.screen(), now);
                if ground.at_ground() {
                    overlay.erase(parser.screen(), &mut out);
                    overlay.draw(
                        &predictor.visible(),
                        predictor.visible_cursor(),
                        parser.screen(),
                        &mut out,
                    );
                }
            }
            Ok(Ev::Out(bytes)) => {
                overlay.erase(parser.screen(), &mut out);
                out.extend_from_slice(&bytes);
                parser.process(&bytes);
                ground.feed(&bytes);
                predictor.output(parser.screen(), now);
                if ground.at_ground() {
                    overlay.draw(
                        &predictor.visible(),
                        predictor.visible_cursor(),
                        parser.screen(),
                        &mut out,
                    );
                }
            }
            Ok(Ev::Closed) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Ev::Resize) => {
                // Pixels count too: the same columns on a sharper screen (the laptop's own
                // vs. an external display) is a different size to a program drawing images.
                let now_size = term::window();
                if !same(&now_size, &size) {
                    overlay.erase(parser.screen(), &mut out);
                    size = now_size;
                    // The pty passes the new size on to ssh, which tells the other side.
                    unsafe {
                        libc::ioctl(
                            std::os::fd::AsRawFd::as_raw_fd(&master),
                            libc::TIOCSWINSZ,
                            &size,
                        )
                    };
                    parser.screen_mut().set_size(size.ws_row, size.ws_col);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if predictor.check(parser.screen(), now) && ground.at_ground() {
                    overlay.erase(parser.screen(), &mut out);
                    overlay.draw(
                        &predictor.visible(),
                        predictor.visible_cursor(),
                        parser.screen(),
                        &mut out,
                    );
                }
            }
        }
        if !out.is_empty() {
            term::put_bytes(&out);
        }
    }

    let mut out = Vec::new();
    overlay.erase(parser.screen(), &mut out);
    term::put_bytes(&out);
    tidy(parser.screen());
    drop(winch);
    drop(keyboard);
    while let Ok(ev) = rx.try_recv() {
        if let Ev::Key(bytes) = ev {
            leftover.extend_from_slice(&bytes);
        }
    }
    drop(raw);
    let status = child.wait()?;
    Ok(Finished {
        code: status.code().unwrap_or(1),
        leftover,
    })
}
