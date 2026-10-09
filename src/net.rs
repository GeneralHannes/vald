//! Opening the TCP connection for ssh, faster.
//!
//! ssh leaves Nagle's algorithm on during its handshake. On Linux that collides with the
//! other side's delayed ACKs: small writes sit waiting for an ACK that's itself waiting
//! 40 ms, several times over, so a handshake that needs a few milliseconds of work takes
//! ~120. vald opens the connection itself with TCP_NODELAY set from the first byte and
//! hands it to ssh (`ProxyCommand` + `ProxyUseFdpass`); everything else, from host keys to
//! auth, is still ssh's job. On loopback this takes a cold connect from ~120 ms to ~35.

use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::time::Duration;

/// Connect to `addr`, racing a fresh attempt every 250 ms against the earlier ones: on a
/// lossy link a lost SYN otherwise costs a 1 s, then 2 s, then 4 s retry, while a new
/// attempt usually gets through at once. The first to connect wins.
fn connect_racing(addr: std::net::SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let (tx, rx) = std::sync::mpsc::channel();
    let start = std::time::Instant::now();
    let mut last = io::Error::new(io::ErrorKind::TimedOut, "connect timed out");
    let mut running = 0;
    for attempt in 0..6 {
        if attempt > 0 {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(Ok(s)) => return Ok(s),
                Ok(Err(e)) => {
                    running -= 1;
                    last = e;
                    if running == 0 && is_refusal(&last) {
                        return Err(last); // a definite no (nothing listening): don't keep asking
                    }
                }
                Err(_) => {}
            }
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        let tx = tx.clone();
        running += 1;
        std::thread::spawn(move || {
            let _ = tx.send(TcpStream::connect_timeout(&addr, left));
        });
    }
    drop(tx);
    while running > 0 {
        match rx.recv() {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => {
                running -= 1;
                last = e;
            }
            Err(_) => break,
        }
    }
    Err(last)
}

fn is_refusal(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

/// `vald __connect HOST PORT`: run by ssh as its ProxyCommand. Connects, then passes the
/// socket back to ssh over stdout.
pub fn connect_and_pass(host: &str, port: u16, timeout: Duration) -> io::Result<()> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host}: no addresses"));
    for addr in (host, port).to_socket_addrs()? {
        match connect_racing(addr, timeout) {
            Ok(stream) => {
                stream.set_nodelay(true)?;
                // What ssh does on its own sockets (TCPKeepAlive yes, the default).
                let on: libc::c_int = 1;
                unsafe {
                    libc::setsockopt(
                        stream.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_KEEPALIVE,
                        (&raw const on).cast(),
                        std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                    );
                }
                return crate::mux::send_fd(1, stream.as_raw_fd());
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}
