//! The local terminal: raw mode, size, writing, and a keyboard reader thread.

use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

/// Raw mode: keys arrive one by one, nothing is echoed by the terminal itself, and
/// Ctrl-C is just a byte. Dropping this puts the terminal back exactly as it was.
pub struct RawMode(libc::termios);

impl RawMode {
    pub fn on() -> Result<RawMode> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return Err(io::Error::last_os_error()).context("reading the terminal's mode");
            }
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error())
                    .context("switching the terminal to raw mode");
            }
            Ok(RawMode(saved))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}

/// The terminal's size: columns and rows, and its size in pixels when the terminal says
/// (programs on the other side use that to scale images, e.g. a fastfetch logo).
pub fn window() -> libc::winsize {
    for fd in [1, 0, 2] {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return ws;
        }
    }
    libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// (columns, rows)
pub fn size() -> (u16, u16) {
    let ws = window();
    (ws.ws_col, ws.ws_row)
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
/// It sleeps in poll() until either a key arrives or we poke it through a pipe, so an
/// idle session costs no wake-ups at all. It can be paused (while a child process owns
/// the terminal we must not steal its keys): `pause` returns only once the reader is
/// parked, so no keystroke meant for the child can be swallowed. It stops when dropped.
pub struct Keyboard {
    shared: Arc<(Mutex<KbState>, Condvar)>,
    poke: libc::c_int,
}

#[derive(Default)]
struct KbState {
    paused: bool,
    stop: bool,
    parked: bool,
}

impl Keyboard {
    pub fn spawn(mut on_bytes: impl FnMut(Vec<u8>) -> bool + Send + 'static) -> Keyboard {
        let mut fds = [0; 2];
        unsafe { libc::pipe(fds.as_mut_ptr()) };
        let (wake, poke) = (fds[0], fds[1]);
        let shared = Arc::new((Mutex::new(KbState::default()), Condvar::new()));
        let sh = shared.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                {
                    let (lock, cv) = &*sh;
                    let mut st = lock.lock().unwrap();
                    while st.paused && !st.stop {
                        st.parked = true;
                        cv.notify_all();
                        st = cv.wait(st).unwrap();
                    }
                    st.parked = false;
                    if st.stop {
                        break;
                    }
                }
                let mut pfds = [
                    libc::pollfd {
                        fd: 0,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                if unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) } <= 0 {
                    continue;
                }
                if pfds[1].revents != 0 {
                    let mut b = [0u8; 64];
                    unsafe { libc::read(wake, b.as_mut_ptr().cast(), b.len()) };
                    continue; // re-check paused / stop before touching stdin
                }
                let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 || !on_bytes(buf[..n as usize].to_vec()) {
                    break;
                }
            }
            unsafe { libc::close(wake) };
            // Gone for good (stdin closed, or told to stop): never leave `pause` waiting.
            let (lock, cv) = &*sh;
            lock.lock().unwrap().stop = true;
            cv.notify_all();
        });
        Keyboard { shared, poke }
    }

    fn set(&self, f: impl FnOnce(&mut KbState)) {
        let (lock, cv) = &*self.shared;
        f(&mut lock.lock().unwrap());
        cv.notify_all();
        unsafe { libc::write(self.poke, b"!".as_ptr().cast(), 1) };
    }

    /// Stop reading stdin; returns once the reader has really stopped.
    pub fn pause(&self) {
        self.set(|s| s.paused = true);
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap();
        while !st.parked && !st.stop {
            st = cv.wait(st).unwrap();
        }
    }

    pub fn resume(&self) {
        self.set(|s| s.paused = false);
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.set(|s| s.stop = true);
        unsafe { libc::close(self.poke) };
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

/// Where the hang-up handler writes, or -1.
static HANGUP_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_hangup(_: libc::c_int) {
    let fd = HANGUP_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        unsafe { libc::write(fd, b"h".as_ptr().cast(), 1) };
    }
}

/// Call `then` (once, on its own thread) when the terminal goes away (SIGHUP: the
/// window was closed) or we're asked to stop (SIGTERM).
pub fn on_hangup_or_term(then: impl FnOnce() + Send + 'static) {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return;
    }
    HANGUP_FD.store(fds[1], std::sync::atomic::Ordering::SeqCst);
    let handler = on_hangup as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGHUP, handler);
        libc::signal(libc::SIGTERM, handler);
    }
    let read = fds[0];
    thread::spawn(move || {
        let mut b = [0u8; 1];
        if unsafe { libc::read(read, b.as_mut_ptr().cast(), 1) } > 0 {
            then();
        }
    });
}

/// Append a line to the file named by environment variable `var` (VALD_CLIENT_LOG,
/// VALD_SERVER_LOG), if it's set. For debugging; costs nothing when it isn't.
pub fn debug_log(var: &str, msg: impl FnOnce() -> String) {
    if let Some(path) = std::env::var_os(var)
        && let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let _ = writeln!(f, "{} {}", ms % 100_000, msg());
    }
}
