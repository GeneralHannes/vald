//! The UDP wire format: encrypted, authenticated datagrams and the two messages they carry.
//!
//! Every datagram is `counter (8 bytes, big-endian) || ChaCha20-Poly1305(message)`. The key
//! is 256 random bits made by the server and handed to the client over ssh, so only that
//! client can talk to that server. The nonce is the counter plus a direction byte, so the
//! two sides never reuse one. A datagram that fails authentication is dropped silently.
//!
//! Nothing here needs to arrive, or arrive in order: the server sends the screen as a diff
//! from a state the client has confirmed, and the client sends all input the server hasn't
//! confirmed yet. A lost datagram is simply replaced by the next one.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};

pub const KEY_LEN: usize = 32;
/// Keep datagrams under typical path MTUs (and IPv6's 1280 minimum).
pub const MAX_PAYLOAD: usize = 1100;

/// Who sent a datagram. Part of the nonce, so the two directions never collide.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Dir {
    ToServer = 0,
    ToClient = 1,
}

pub struct Crypto {
    cipher: ChaCha20Poly1305,
    out: Dir,
    sent: u64,
    /// Highest counter accepted from the other side (to tell new packets from replays).
    pub highest_seen: u64,
}

fn nonce(dir: Dir, counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[0] = dir as u8;
    n[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::from(n)
}

impl Crypto {
    pub fn new(key: &[u8; KEY_LEN], out: Dir) -> Crypto {
        Crypto {
            cipher: ChaCha20Poly1305::new_from_slice(key).expect("32-byte key"),
            out,
            sent: 0,
            highest_seen: 0,
        }
    }

    pub fn seal(&mut self, msg: &[u8]) -> Vec<u8> {
        self.sent += 1;
        let mut pkt = self.sent.to_be_bytes().to_vec();
        pkt.extend(
            self.cipher
                .encrypt(&nonce(self.out, self.sent), msg)
                .expect("encrypt"),
        );
        pkt
    }

    /// Decrypt and authenticate. Returns the message and whether its counter is the newest
    /// yet (only a newest packet may, say, move the session to a new address).
    pub fn open(&mut self, pkt: &[u8]) -> Option<(Vec<u8>, bool)> {
        let counter = u64::from_be_bytes(pkt.get(..8)?.try_into().ok()?);
        let theirs = match self.out {
            Dir::ToServer => Dir::ToClient,
            Dir::ToClient => Dir::ToServer,
        };
        let msg = self
            .cipher
            .decrypt(&nonce(theirs, counter), &pkt[8..])
            .ok()?;
        let newest = counter > self.highest_seen;
        if newest {
            self.highest_seen = counter;
        }
        Some((msg, newest))
    }
}

pub fn new_key() -> [u8; KEY_LEN] {
    let mut k = [0u8; KEY_LEN];
    getrandom::fill(&mut k).expect("system randomness");
    k
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<[u8; KEY_LEN]> {
    if s.len() != KEY_LEN * 2 {
        return None;
    }
    let mut k = [0u8; KEY_LEN];
    for (i, byte) in k.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(k)
}

// ----- messages -----

/// Client → server.
#[derive(Debug, PartialEq, Clone, Default)]
pub struct Up {
    /// The newest screen state the client has applied.
    pub have: u64,
    /// Offset (in the whole session's input) of the first byte of `input`.
    pub input_at: u64,
    pub input: Vec<u8>,
    pub rows: u16,
    pub cols: u16,
}

/// Server → client: one fragment of "how to get from state `base` to state `state`".
#[derive(Debug, PartialEq, Clone, Default)]
pub struct Down {
    pub state: u64,
    /// The state the diff starts from; 0 means "from scratch" (a full redraw).
    pub base: u64,
    /// Every input byte before this offset has been applied.
    pub input_done: u64,
    pub frag: u16,
    pub frags: u16,
    /// The session's program has exited.
    pub ended: bool,
    pub data: Vec<u8>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u16()? as usize;
        Some(self.take(n)?.to_vec())
    }
}

impl Up {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(32 + self.input.len());
        b.extend(self.have.to_be_bytes());
        b.extend(self.input_at.to_be_bytes());
        b.extend(self.rows.to_be_bytes());
        b.extend(self.cols.to_be_bytes());
        b.extend((self.input.len() as u16).to_be_bytes());
        b.extend(&self.input);
        b
    }
    pub fn decode(b: &[u8]) -> Option<Up> {
        let mut r = Reader(b);
        Some(Up {
            have: r.u64()?,
            input_at: r.u64()?,
            rows: r.u16()?,
            cols: r.u16()?,
            input: r.bytes()?,
        })
    }
}

impl Down {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(40 + self.data.len());
        b.extend(self.state.to_be_bytes());
        b.extend(self.base.to_be_bytes());
        b.extend(self.input_done.to_be_bytes());
        b.extend(self.frag.to_be_bytes());
        b.extend(self.frags.to_be_bytes());
        b.push(self.ended as u8);
        b.extend((self.data.len() as u16).to_be_bytes());
        b.extend(&self.data);
        b
    }
    pub fn decode(b: &[u8]) -> Option<Down> {
        let mut r = Reader(b);
        Some(Down {
            state: r.u64()?,
            base: r.u64()?,
            input_done: r.u64()?,
            frag: r.u16()?,
            frags: r.u16()?,
            ended: r.u8()? != 0,
            data: r.bytes()?,
        })
    }
}

/// Split a diff into datagram-sized fragments.
pub fn fragments(state: u64, base: u64, input_done: u64, ended: bool, data: &[u8]) -> Vec<Down> {
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(MAX_PAYLOAD).collect()
    };
    let frags = chunks.len() as u16;
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| Down {
            state,
            base,
            input_done,
            frag: i as u16,
            frags,
            ended,
            data: c.to_vec(),
        })
        .collect()
}

/// Puts fragments back together; only the newest state being assembled is kept.
#[derive(Default)]
pub struct Assembler {
    state: u64,
    base: u64,
    parts: Vec<Option<Vec<u8>>>,
}

impl Assembler {
    /// Add a fragment; returns (base, state, whole diff) once a state is complete.
    pub fn add(&mut self, d: &Down) -> Option<(u64, u64, Vec<u8>)> {
        if d.frags == 0 || d.frag >= d.frags {
            return None;
        }
        if (d.state, d.base) != (self.state, self.base) || self.parts.len() != d.frags as usize {
            if d.state < self.state {
                return None; // older than what we're already building
            }
            self.state = d.state;
            self.base = d.base;
            self.parts = vec![None; d.frags as usize];
        }
        self.parts[d.frag as usize] = Some(d.data.clone());
        if self.parts.iter().all(Option::is_some) {
            let whole = self.parts.drain(..).flatten().flatten().collect();
            return Some((self.base, self.state, whole));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_round_trip() {
        let key = new_key();
        let mut client = Crypto::new(&key, Dir::ToServer);
        let mut server = Crypto::new(&key, Dir::ToClient);
        let pkt = client.seal(b"hello");
        assert_eq!(server.open(&pkt), Some((b"hello".to_vec(), true)));
        assert_eq!(server.open(&pkt), Some((b"hello".to_vec(), false))); // replay: not newest
        let back = server.seal(b"hi");
        assert_eq!(client.open(&back).map(|m| m.0), Some(b"hi".to_vec()));
    }

    #[test]
    fn tampering_and_wrong_keys_are_rejected() {
        let key = new_key();
        let mut client = Crypto::new(&key, Dir::ToServer);
        let mut server = Crypto::new(&key, Dir::ToClient);
        let mut pkt = client.seal(b"hello");
        let last = pkt.len() - 1;
        pkt[last] ^= 1;
        assert!(server.open(&pkt).is_none());
        let mut stranger = Crypto::new(&new_key(), Dir::ToServer);
        assert!(server.open(&stranger.seal(b"hello")).is_none());
        // A packet can't be reflected back at its sender as if from the other side.
        let mut c2 = Crypto::new(&key, Dir::ToServer);
        let own = client.seal(b"x");
        assert!(c2.open(&own).is_none());
    }

    #[test]
    fn key_hex_round_trip() {
        let k = new_key();
        assert_eq!(unhex(&hex(&k)), Some(k));
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn messages_round_trip() {
        let up = Up {
            have: 7,
            input_at: 100,
            input: b"ls\r".to_vec(),
            rows: 24,
            cols: 80,
        };
        assert_eq!(Up::decode(&up.encode()), Some(up));
        let down = Down {
            state: 9,
            base: 7,
            input_done: 103,
            frag: 1,
            frags: 2,
            ended: true,
            data: vec![1, 2],
        };
        assert_eq!(Down::decode(&down.encode()), Some(down));
        assert_eq!(Up::decode(&[1, 2, 3]), None);
    }

    #[test]
    fn fragments_reassemble_in_any_order() {
        let data: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let mut frags = fragments(5, 4, 0, false, &data);
        assert_eq!(frags.len(), 3);
        frags.reverse();
        let mut a = Assembler::default();
        assert!(a.add(&frags[0]).is_none());
        assert!(a.add(&frags[1]).is_none());
        assert_eq!(a.add(&frags[2]), Some((4, 5, data)));
    }

    #[test]
    fn a_newer_state_replaces_a_half_built_one() {
        let big: Vec<u8> = vec![7; 2000];
        let old = fragments(5, 4, 0, false, &big);
        let new = fragments(6, 4, 0, false, b"tiny");
        let mut a = Assembler::default();
        assert!(a.add(&old[0]).is_none());
        assert_eq!(a.add(&new[0]), Some((4, 6, b"tiny".to_vec())));
        assert!(a.add(&old[1]).is_none()); // stale
    }
}
