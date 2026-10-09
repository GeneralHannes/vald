# vald

**A remote shell over ssh where typing is instant, even in vim.**

![nvim over a 500 ms link: without prediction on the left, vald on the right](docs/demo/compare.gif)

With plain ssh, every key you press travels to the server and back before it shows up.
That's fine on a LAN. On hotel Wi-Fi, a phone hotspot or another continent, it means
typing into treacle.

vald shows your keystrokes **before** the other machine answers, and needs nothing
installed on the server: just `ssh` and `bash`. It has two modes:

- **Line mode** (`vald`, `vald sh`). You edit the command line locally, so every key,
  arrow and backspace is instant, with remote Tab completion and history. When you press
  Enter, the line goes to a long-lived bash on the other machine.
- **Full-terminal mode** (`vald tty`, and automatically for `vim`, `htop`, `less`…). A
  real remote terminal, with vald predicting what each key will show and drawing it at
  once, like [mosh](https://mosh.org). Wrong guesses are never shown, so vim's normal
  mode and password prompts behave exactly as they would over plain ssh.

![line mode: remote Tab completion, history, and nvim inside the same session](docs/demo/shell.gif)

![the network drops mid-command; vald reconnects and nothing is lost](docs/demo/roam.gif)

<sub>All demos are real recordings of vald, with the network delay simulated
(`VALD_LAG_MS`). See [`docs/demo`](docs/demo) to re-record them.</sub>

## Features

- **Survives dropped connections.** Wi-Fi switch, laptop sleep, server-side hiccup: the
  shell keeps running on the host, vald reconnects by itself, replays whatever was printed
  meanwhile, and runs anything you typed while offline. Still nothing installed.

- **Instant typing everywhere.** Local line editing in the shell; predictive echo in
  full-screen programs.
- **Remote Tab completion.** Files and commands complete against the *remote* machine.
- **It's a real shell.** `cd`, `export`, aliases and functions persist between commands.
- **Fast connections.** One shared ssh connection (ControlMaster) means no handshake per
  command. `vald run` and `vald both` reuse it.
- **Two machines as one.** `vald both 'df -h /'` runs here and there at once, output
  labelled per machine.
- **No server install.** It uses your existing keys, agent and `~/.ssh/config`.
- **Optional UDP mode for terrible networks.** `vald tty --udp` syncs the screen over
  encrypted UDP like mosh, so lost packets never stall it. It needs vald on the host,
  and copies itself there when the host has the same OS and CPU.

## Install

```sh
brew install generalhannes/tap/vald   # macOS / Linux (Homebrew)
yay -S vald                           # Arch (AUR), builds from source
yay -S vald-bin                       # Arch (AUR), prebuilt binary
cargo install --git https://github.com/GeneralHannes/vald
```

Prebuilt binaries for Linux and macOS (x86_64 and ARM) are on the
[releases page](https://github.com/GeneralHannes/vald/releases).

## Use

```sh
vald sh me@server            # line-mode shell (no config needed)
vald                         # same, on your default host
vald tty                     # full terminal with predictive echo
vald tty --udp               # same over UDP: for lossy links (needs vald on the host)
vald run df -h               # one command, over the shared connection
vald both 'uptime; df -h /'  # here AND there at once, output labelled per machine
vald bench                   # fresh ssh vs shared connection, ms per command
vald up | status | down      # manage the shared connection
```

`--predict adaptive|always|never` controls the predictive echo. `adaptive` (the
default) turns it on once the round trip is over 5 ms. Wrong guesses are never shown, so
there's no downside to drawing early, and it even hides the ~10 ms that OpenSSH 9.5+ adds
to each key to obscure your typing rhythm, while keeping that protection on.

In line mode:

| Key | Does |
|---|---|
| ←/→, Ctrl-A/E, Alt-B/F, Ctrl-←/→ | move by character / line / word |
| ↑/↓ | history; if you've typed something, only matches starting with it |
| Tab | complete on the remote machine (files, dirs, commands) |
| Ctrl-W, Ctrl-U, Ctrl-K | delete word / to start / to end |
| Ctrl-C | clear the line, or interrupt the running command |
| Ctrl-L | clear the screen |
| Ctrl-D | quit (on an empty line) |

History is kept per host in `~/.local/state/vald/history/`. Lines starting with a
space aren't saved.

## Performance

Measured over a real ssh connection to the same machine (OpenSSH 10, Linux), from raw
terminal bytes; slower links are simulated with `VALD_LAG_MS`.

| | plain `ssh` | vald |
|---|---|---|
| key press to screen, loopback | 10 ms¹ | **0.07 ms** (line mode and tty) |
| key press to screen, 100 / 300 ms round trip | 100 / 300 ms | **0.07 ms**² |
| Enter to output (`echo`) | 8–11 ms | **0.6 ms** |
| type a command at launch → its output | 464 ms³ | **10 ms** (connection open)⁴, **42 ms** (cold)⁵ |
| `vald run true` | 120 ms | **2.6 ms** (connection open), **39 ms** (cold)⁵ |
| prompt on screen after launch | 120+ ms | **3 ms** |
| `seq 1 500000` (3.4 MB of output) | 0.86 s | **0.45 s** |
| idle CPU wake-ups | – | **0** |

¹ OpenSSH 9.5+ sends keys on a ~20 ms clock to hide your typing rhythm. vald keeps that
protection on and hides the delay with prediction instead (`obscure_keystrokes = false`
turns it off, if you prefer).
² After the first key of each burst, which waits for one round trip to confirm.
³ ssh starts your full interactive shell (`.zshrc` and all); vald starts a lean bash with
a saved copy of your login environment.
⁴ While the shared connection is open, vald talks to its socket directly instead of
starting `ssh`. By default it stays open until it drops (`persist` in the config), so
only the first session after a reboot or network change pays for a new connection.
⁵ ssh leaves Nagle's algorithm on during its handshake, which on Linux stalls against
delayed ACKs in 40 ms steps. vald opens the TCP connection itself with `TCP_NODELAY` and
hands it to ssh (`ProxyUseFdpass`); host keys, auth and everything else stay ssh's job.
Hosts with their own `ProxyCommand` or `ProxyJump` are left alone.

## Configure

`~/.config/vald/config.toml`. See [`examples/config.toml`](examples/config.toml):

```toml
default = "linux"

[hosts.linux]
ssh = "me@linux-box.local"

[hosts.mac]
ssh = "me@macbook.local"
```

Then `vald sh mac`, `vald -H mac run uptime`, or `VALD_HOST=mac vald`.

The host `local` runs everything on this machine. Add `VALD_LAG_MS=200` to feel what
vald does on a slow link without leaving your desk.

## How it works

**Line mode.** `ssh -T host` starts your login shell (for your normal `PATH`), which
`exec`s a plain `bash` that reads commands from vald. Each line you enter is sent as
`eval '<line>' </dev/null` plus a hidden marker (`\x1e<exit code> <cwd>\x1e`), so vald
knows when it's done, how it went and where you are. Tab sends a `compgen` query to the
same bash.

**Full-terminal mode.** vald runs `ssh -t` inside a local pseudo-terminal and passes the
output straight through to your terminal, untouched, so colours, mouse and scrollback all
work. It also feeds a copy to a terminal emulator ([vt100](https://crates.io/crates/vt100))
to know where the cursor is and what every cell holds. When you type a letter, vald draws
it at the cursor right away. When the real screen arrives, the cells it covered are
restored exactly and the real output takes over.

Guesses are grouped into *epochs*, an idea borrowed from mosh. Every control key (Enter,
Esc, arrows) starts a new one, and a new epoch's guesses stay **hidden** until one is
confirmed by the real screen. So in vim insert mode the first letter waits for the network
and the rest are instant, while in normal mode (where `j` moves instead of typing) nothing
wrong is ever drawn. A letter that was already on screen never counts as confirmation.

## Limitations

- Line mode runs commands without a terminal: programs that only colour or format when
  attached to one print plainly (`ls` and `grep` are handled), and a command that reads
  its own input (`read`, a `y/N` prompt) gets end-of-file. Use `vald tty`, or add the
  program to `tty_commands` in the config.
- Ctrl-C in line mode can't stop a loop running inside bash itself
  (`while true; do :; done`), only programs it starts.
- Keys typed while a full-screen program is still shutting down go to that program, as
  they would over plain ssh.
- Prediction covers typing, Backspace at the end of a line, and ←/→. Other keys
  (Delete, Ctrl-arrows, scrolling) arrive at network speed.
- Over ssh, line mode survives dropped connections but `vald tty` doesn't; use
  `vald tty --udp` for that.
- UDP mode needs UDP ports 60001-61000 open on the host and vald on it. Like mosh, it
  draws in the alternate screen, so there's no native scrollback. Ctrl-^ then `.` quits
  if the host is unreachable.
- Over ssh on very lossy links (25%+ loss) TCP stalls: typing stays instant, but output
  lags. That's what `--udp` is for.
- The remote side needs bash (any version since 3.2, so stock macOS is fine). Unix only
  (Linux, macOS, BSD).

## Compared with mosh

[mosh](https://mosh.org) pioneered predictive echo, and vald borrows its central idea.
Here are both on the same simulated 500 ms round trip, typing the same keys at the same
moments into a stock nvim (mosh 1.4 with default settings; mosh underlines its guesses):

![mosh on the left, vald on the right, both on a 500 ms link](docs/demo/compare-mosh.gif)

On a real network, emulated by the kernel (`tc netem` in a private network namespace:
100 ms round trip, packets dropped at random), measured from what's on screen:

| | | 0% loss | 10% loss | 25% loss |
|---|---|---|---|---|
| **start** (cold, to a prompt) | ssh | 1321 ms | | |
| | mosh | 1777 ms | | |
| | **vald** | **1045 ms** | | |
| | vald --udp | 1150 ms | | |
| **typing** (key → screen, p50 / max) | ssh | 103 / 120 ms | 232 / 706 ms | 447 / 5000 ms |
| | mosh | 0.1 / 110 ms | 0.1 / 160 ms | 0.1 / 208 ms |
| | **vald --udp** | **0.1 / 100 ms** | **0.1 / 101 ms** | **0.1 / 101 ms** |
| **screen age** (p50 / p99) | ssh | 60 / 72 ms | 113 / 645 ms | 2018 / 8868 ms |
| | mosh | 86 / 118 ms | 91 / 214 ms | 99 / 325 ms |
| | vald (ssh) | 60 / 71 ms | 110 / 374 ms | 484 / 3226 ms |
| | **vald --udp** | **61 / 71 ms** | **63 / 94 ms** | **65 / 112 ms** |

Start times on lossy links swing widely from run to run (every tool begins with an ssh
handshake over TCP), but vald started first in every run.
"Screen age" is how out of date the screen is while a program prints continuously: the
remote side prints its clock every 20 ms and the client measures the newest one visible.
mosh paces its screen updates to the link; vald's UDP mode sends a diff as soon as
anything changes (at most every 8 ms), always from a screen the client has confirmed, so
a lost datagram is simply replaced by the next one.

Both survive a network change or a laptop sleep (vald's line mode reattaches to the same
shell and replays what you missed; UDP mode follows the client to its new address).
vald needs **nothing installed on the server** unless you use `--udp`, starts faster, and
adds a line-mode shell with remote Tab completion and tools for working across machines.

<sub>How: mosh vs vald demo with the delay simulated (`VALD_LAG_MS` for vald, a UDP relay
for mosh: [`docs/demo`](docs/demo)); network table with real kernel delay and loss.</sub>

## License

[MIT](LICENSE)
