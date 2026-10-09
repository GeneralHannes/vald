# How vald works

## Line mode (`vald`, `vald sh`)

`ssh -T host` starts a plain `bash` on the host that reads commands from vald. The line
you're typing never leaves your machine until you press Enter: editing, history and the
prompt are all local. Each line is sent as `eval '<line>' </dev/null` plus a hidden marker
(`\x1e<exit code> <cwd>\x1e`), so vald knows when the command is done, how it went and
where you are. Tab sends a `compgen` query to the same bash.

Programs that need a real terminal (`vim`, `htop`, `less`, `sudo`, a bare `python`…) are
detected and run in full-terminal mode for that one command.

**Roaming.** The session's bash runs detached on the host, reading commands from a FIFO it
also holds open for writing (so it never sees end-of-file), and writing to a log file. vald
bridges to it with `cat` and `tail -f`. When the connection drops, the prompt stays alive
and typing is queued; vald reconnects with backoff and reattaches from the last byte it
saw, so output printed meanwhile is replayed and queued commands run in the same shell.
Closing the terminal (SIGHUP) ends the session; abandoned ones are tidied after 24 h.

**Startup.** Your login shell's files (`.zprofile`…) set `PATH` and friends, but running
them every time is slow, so vald saves their result on the host (mode 600, since a profile
may export tokens) and loads it straight into bash, refreshing it in the background at
most every 10 minutes.

## Full-terminal mode (`vald tty`)

vald runs `ssh -t` inside a local pseudo-terminal and passes the output straight through,
untouched, so colours, mouse and scrollback all work. It also feeds a copy to a terminal
emulator ([vt100](https://crates.io/crates/vt100)) to know where the cursor is and what
every cell holds. When you type a letter, vald draws it at the cursor right away; when the
real screen arrives, the cells it covered are restored exactly and the real output takes
over.

**Never showing anything wrong.** Guesses are grouped into *epochs*, an idea from mosh.
Keys whose effect can't be predicted (Enter, Esc, Ctrl-anything) start a new epoch, and a
new epoch's guesses stay hidden until one is confirmed by the real screen. So in vim insert
mode the first letter waits for the network and the rest are instant, while in normal mode
(where `j` moves instead of typing) nothing wrong is ever drawn. Also:

- A letter that was already in that cell never counts as a confirmation.
- A guess is dropped the moment the cursor passes its cell, or leaves its row, without the
  letter appearing (judged only while the program shows its cursor: programs hide it while
  redrawing elsewhere).
- ←/→ move the predicted cursor; Backspace at the end of a line blanks a cell.
- On a lossy link a correct guess's echo can be late; lateness alone only ends a shown
  guess after 3 s.

## UDP mode (`vald tty --udp`)

vald logs in over ssh and runs `vald __server` on the host (copying itself to
`~/.cache/vald/bin` first when the host has the same OS and CPU, or using an installed
vald of the same version). The server picks a UDP port in 60001-61000 and a fresh 256-bit
key, prints them over ssh, detaches, and runs your shell in a terminal.

The server keeps its own copy of that screen and sends the client the difference between
the screen now and the last screen the client confirmed, as soon as anything changes (at
most every 8 ms). A lost datagram is simply replaced by the next one; nothing waits for a
resend. The client keeps its last 32 screens, so a lost confirmation costs nothing either.
Typing is resent until the server confirms it. Datagrams are ChaCha20-Poly1305 with a
counter nonce; the server follows the client to a new address when a packet with a newer
counter arrives from it (roaming). The server answers terminal queries itself (cursor
position, device attributes), as a real terminal would. Ctrl-^ then `.` quits.

## Connecting fast

- **Shared connection.** ssh's ControlMaster keeps one connection open (by default until it
  drops). vald talks to its socket directly, using OpenSSH's documented mux protocol and fd
  passing, instead of starting `ssh` for every session: 2.6 ms for `vald run true`.
- **TCP_NODELAY from the first byte.** ssh leaves Nagle's algorithm on during its handshake,
  which on Linux stalls against delayed ACKs in 40 ms steps. vald opens the TCP connection
  itself and hands it to ssh (`ProxyCommand` + `ProxyUseFdpass`); host keys, auth and
  encryption stay ssh's job. Loopback cold start: 120 → 39 ms. Hosts whose ssh config has
  its own `ProxyCommand`/`ProxyJump` are left alone (checked once, cached until the config
  changes).
- **Racing connection attempts.** On a lossy link a lost SYN costs the kernel's 1 s, 2 s,
  4 s… retries; vald starts a fresh attempt every 250 ms and keeps the first that connects.
  At 25% loss this took starts from 2-17 s down to 2.5-3.7 s.
- **Keystroke pacing.** OpenSSH 9.5+ sends keys on a ~20 ms clock so your typing rhythm
  can't be read off the wire. vald leaves that on and hides the delay with prediction
  (`obscure_keystrokes = false` turns it off, if you prefer).

## How the numbers were measured

- **Loopback**: a throwaway `sshd` on 127.0.0.1, timings from raw terminal bytes.
- **Simulated delay**: `VALD_LAG_MS` (vald) and a UDP relay ([`demo/udpdelay.py`](demo/udpdelay.py))
  for mosh, 250 ms each way for both.
- **Real network emulation**: every tool runs inside a private network namespace where the
  kernel delays and drops packets (`tc netem`), no root needed. "Screen age" is how stale
  the screen is while the host prints its clock every 20 ms, read from an emulated screen.
- The demos are real recordings ([`demo/`](demo/)); `demo/render.sh` re-records them.
