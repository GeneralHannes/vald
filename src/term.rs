//! The local terminal: raw mode, size, writing, and a keyboard reader thread.

use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

/// Raw mode: keys arrive one by one, nothing is echoed by the terminal itself, and
/// Ctrl-C is just a byte. Dropping this restores the terminal.
pub struct RawMode;

impl RawMode {
    pub fn on() -> Result<RawMode> {
        crossterm::terminal::enable_raw_mode().context("switching the terminal to raw mode")?;
        Ok(RawMode)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// (columns, rows)
pub fn size() -> (u16, u16) {
    crossterm::terminal::size().unwrap_or((80, 24))
}

pub fn cols() -> usize {
    size().0 as usize
}

pub fn put(s: &str) {
    put_bytes(s.as_bytes());
}

pub fn put_bytes(b: &[u8]) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b);
    let _ = out.flush();
}

/// Reads the keyboard on its own thread and hands each burst of bytes to a callback.
///
/// It can be paused (while a child process owns the terminal we must not steal its
/// keys) and it stops when dropped. It only reads after poll() says input is waiting
/// and it isn't paused, so a paused reader never swallows a keystroke.
pub struct Keyboard {
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Keyboard {
    pub fn spawn(mut on_bytes: impl FnMut(Vec<u8>) -> bool + Send + 'static) -> Keyboard {
        let paused = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (p, s) = (paused.clone(), stop.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while !s.load(Ordering::SeqCst) {
                if p.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let mut pfd = libc::pollfd {
                    fd: 0,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = unsafe { libc::poll(&mut pfd, 1, 20) };
                if ready <= 0 || p.load(Ordering::SeqCst) || s.load(Ordering::SeqCst) {
                    continue;
                }
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 || !on_bytes(buf[..n as usize].to_vec()) {
                    break;
                }
            }
        });
        Keyboard { paused, stop }
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(25)); // let an in-flight poll() time out
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(25));
    }
}

/// Artificial latency for trying vald without a slow network (and for demos):
/// VALD_LAG_MS=200 delays everything to and from the other side by 200 ms each way.
pub fn lag() -> Option<Duration> {
    std::env::var("VALD_LAG_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}

/// Runs `act` on each item `delay` after it was sent, in order, on its own thread.
pub struct Delayed<T> {
    tx: std::sync::mpsc::Sender<(std::time::Instant, T)>,
    delay: Duration,
}

impl<T: Send + 'static> Delayed<T> {
    pub fn new(delay: Duration, mut act: impl FnMut(T) -> bool + Send + 'static) -> Delayed<T> {
        let (tx, rx) = std::sync::mpsc::channel::<(std::time::Instant, T)>();
        thread::spawn(move || {
            for (due, item) in rx {
                let now = std::time::Instant::now();
                if due > now {
                    thread::sleep(due - now);
                }
                if !act(item) {
                    break;
                }
            }
        });
        Delayed { tx, delay }
    }

    pub fn send(&self, item: T) -> bool {
        self.tx
            .send((std::time::Instant::now() + self.delay, item))
            .is_ok()
    }
}
