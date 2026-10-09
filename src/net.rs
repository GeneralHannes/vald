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

/// `vald __connect HOST PORT`: run by ssh as its ProxyCommand. Connects, then passes the
/// socket back to ssh over stdout.
pub fn connect_and_pass(host: &str, port: u16, timeout: Duration) -> io::Result<()> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host}: no addresses"));
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, timeout) {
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
