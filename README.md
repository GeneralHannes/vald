# vald

**A remote shell over ssh where typing is instant.**

With plain ssh, every key you press travels to the server and back before it shows up.
That's fine on a LAN. On hotel Wi-Fi, a phone hotspot or another continent, it means
typing into treacle.

vald splits the job in two. You edit the command line **locally**, so every key, arrow
and backspace is instant. When you press Enter, the finished line goes to the remote
machine, where one long-lived bash runs it and streams the output back.

```
  your terminal                          the remote machine
  ┌───────────────────────┐   one ssh    ┌────────────────┐
  │ line editor, history, │──line+Enter─▶│ bash, waiting  │
  │ prompt (all local)    │◀──output─────│ for lines      │
  └───────────────────────┘              └────────────────┘
```

- **Instant typing.** Editing, history and the prompt are all local.
- **Remote Tab completion.** Files and commands complete against the *remote* machine.
- **It's a real shell.** `cd`, `export`, aliases and functions persist between commands.
- **Full-screen apps still work.** `vim`, `htop`, `less`, `sudo`… switch automatically to a
  real ssh terminal for that one command, then you're back in line mode.
- **Fast connections.** One shared ssh connection (ControlMaster) means no handshake per
  command. `vald run` and `vald both` reuse it.
- **No server install.** It needs only `ssh` and `bash` on the other end, and it uses your
  existing keys, agent and `~/.ssh/config`.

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
vald sh me@server            # instant-typing shell (no config needed)
vald                         # same, on your default host
vald run df -h               # one command, over the shared connection
vald both 'uptime; df -h /'  # here AND there at once, output labelled per machine
vald tty                     # plain ssh, when you want it
vald bench                   # fresh ssh vs shared connection, ms per command
vald up | status | down      # manage the shared connection
```

In the shell:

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

The host `local` runs everything on this machine, which is handy for trying vald out.

## How it works

1. `ssh -T host` starts your login shell (for your normal `PATH`), which `exec`s a plain
   `bash` that reads commands from vald.
2. Each line you enter is sent as `eval '<line>' </dev/null`, followed by a `printf` of a
   hidden marker (`\x1e<exit code> <cwd>\x1e`). When vald sees the marker, the command
   is done, and it has the exit code and directory for the next prompt.
3. Tab sends a small `compgen` query to the same bash; the answers come back between
   markers.
4. Ctrl-C runs `pkill -INT -P <bash pid>` over the shared connection.

## Limitations

- Commands run without a terminal, so tools that only colour or format when attached to
  one (`ls`, `grep` are handled) print plainly. Use `vald tty`, or add the program to
  `tty_commands`.
- A command that reads its own input (`read`, a `y/N` prompt) gets end-of-file. Run those
  via `vald tty`.
- Ctrl-C can't stop a loop running inside bash itself (`while true; do :; done`), only
  programs it starts.
- The remote side needs bash (any version since 3.2, so stock macOS is fine).
- Unix only (Linux, macOS, BSD).

## Compared with mosh

[mosh](https://mosh.org) predicts what each keystroke will do *anywhere* on screen, even
inside vim, and survives roaming between networks. It needs a server install and UDP ports.
vald is narrower: it makes the **command line** instant, and needs nothing on the server
but ssh and bash. Use mosh if you live in remote vim; use vald if you mostly run commands.

## License

MIT or Apache-2.0, at your option.
