//! Talking to ssh's shared connection directly.
//!
//! Once a shared connection (ControlMaster) is open, every further `ssh` you start just
//! connects to its Unix socket and asks for a new session. Starting the `ssh` program for
//! that costs a few milliseconds, so vald speaks the socket's protocol itself
//! (OpenSSH's PROTOCOL.mux): say hello, ask for a session running a command, and hand
//! over the stdin/stdout/stderr it should use. If anything about this fails, callers fall
//! back to running `ssh`, which also (re)opens the shared connection.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

const MUX_MSG_HELLO: u32 = 0x0000_0001;
const MUX_C_NEW_SESSION: u32 = 0x1000_0002;
const MUX_S_PERMISSION_DENIED: u32 = 0x8000_0002;
const MUX_S_FAILURE: u32 = 0x8000_0003;
const MUX_S_EXIT_MESSAGE: u32 = 0x8000_0004;
const MUX_S_SESSION_OPENED: u32 = 0x8000_0006;
const MUX_S_TTY_ALLOC_FAIL: u32 = 0x8000_0008;
const SSHMUX_VER: u32 = 4;
const NO_ESCAPE_CHAR: u32 = 0xffff_ffff;

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_str(buf: &mut Vec<u8>, s: &[u8]) {
    put_u32(buf, s.len() as u32);
    buf.extend_from_slice(s);
}

fn bad(msg: &str) -> io::Error {
    io::Error::other(msg.to_string())
}

/// A session opened through the shared connection.
pub struct Session {
    sock: UnixStream,
    id: u32,
}

fn send_packet(sock: &mut UnixStream, body: &[u8]) -> io::Result<()> {
    let mut pkt = Vec::with_capacity(body.len() + 4);
    put_str(&mut pkt, body);
    sock.write_all(&pkt)
}

fn read_packet(sock: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    sock.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > 256 * 1024 {
        return Err(bad("oversized mux packet"));
    }
    let mut body = vec![0u8; len];
    sock.read_exact(&mut body)?;
    Ok(body)
}

fn u32_at(b: &[u8], i: usize) -> io::Result<u32> {
    b.get(i..i + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| bad("short mux packet"))
}

/// Pass one file descriptor over the socket (SCM_RIGHTS), with the single zero byte of
/// payload that OpenSSH's mm_send_fd uses.
fn send_fd(sock: &UnixStream, fd: RawFd) -> io::Result<()> {
    unsafe {
        let mut byte = 0u8;
        let mut iov = libc::iovec {
            iov_base: (&raw mut byte).cast(),
            iov_len: 1,
        };
        let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
        let mut control = vec![0u8; space];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), fd);
        loop {
            let n = libc::sendmsg(sock.as_raw_fd(), &msg, 0);
            if n == 1 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if n == -1 && err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(if n == -1 { err } else { bad("short sendmsg") });
        }
    }
}

impl Session {
    /// Ask the shared connection at `socket` for a session running `command`, with the
    /// given stdin, stdout and stderr. Fails quickly if there's no live shared connection.
    pub fn open(
        socket: &Path,
        command: &str,
        want_tty: bool,
        fds: [RawFd; 3],
    ) -> io::Result<Session> {
        let mut sock = UnixStream::connect(socket)?;

        let mut hello = Vec::new();
        put_u32(&mut hello, MUX_MSG_HELLO);
        put_u32(&mut hello, SSHMUX_VER);
        send_packet(&mut sock, &hello)?;
        let theirs = read_packet(&mut sock)?;
        if u32_at(&theirs, 0)? != MUX_MSG_HELLO || u32_at(&theirs, 4)? != SSHMUX_VER {
            return Err(bad("unexpected mux hello"));
        }

        let request_id = 1;
        let mut req = Vec::new();
        put_u32(&mut req, MUX_C_NEW_SESSION);
        put_u32(&mut req, request_id);
        put_str(&mut req, b""); // reserved
        put_u32(&mut req, want_tty as u32);
        put_u32(&mut req, 0); // X11 forwarding
        put_u32(&mut req, 0); // agent forwarding
        put_u32(&mut req, 0); // subsystem
        put_u32(&mut req, NO_ESCAPE_CHAR);
        let term = std::env::var("TERM").unwrap_or_default();
        put_str(&mut req, if want_tty { term.as_bytes() } else { b"" });
        put_str(&mut req, command.as_bytes());
        send_packet(&mut sock, &req)?;
        for fd in fds {
            send_fd(&sock, fd)?;
        }

        let reply = read_packet(&mut sock)?;
        match u32_at(&reply, 0)? {
            MUX_S_SESSION_OPENED if u32_at(&reply, 4)? == request_id => Ok(Session {
                sock,
                id: u32_at(&reply, 8)?,
            }),
            MUX_S_PERMISSION_DENIED | MUX_S_FAILURE => {
                Err(bad("shared connection refused the session"))
            }
            _ => Err(bad("unexpected mux reply")),
        }
    }

    /// Wait for the remote command to finish; its exit status.
    pub fn wait(&mut self) -> io::Result<i32> {
        loop {
            let pkt = read_packet(&mut self.sock)?;
            match u32_at(&pkt, 0)? {
                MUX_S_EXIT_MESSAGE if u32_at(&pkt, 4)? == self.id => {
                    return Ok(u32_at(&pkt, 8)? as i32);
                }
                MUX_S_TTY_ALLOC_FAIL => continue,
                _ => continue,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_are_length_prefixed_big_endian() {
        let mut b = Vec::new();
        put_u32(&mut b, MUX_MSG_HELLO);
        put_str(&mut b, b"ab");
        assert_eq!(b, [0, 0, 0, 1, 0, 0, 0, 2, b'a', b'b']);
    }

    #[test]
    fn no_socket_fails_fast() {
        let t = std::time::Instant::now();
        let r = Session::open(Path::new("/nonexistent/vald-mux"), "true", false, [0, 1, 2]);
        assert!(r.is_err());
        assert!(t.elapsed() < std::time::Duration::from_millis(100));
    }
}
