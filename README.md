# vald

**Instant typing over ssh: in your shell, in vim, on terrible networks.**
Nothing to install on the server.

![nvim over a 500 ms link: no prediction on the left, vald on the right](docs/demo/compare.gif)

<table>
<tr>
<td width="50%"><img src="docs/demo/loss.gif" alt="25% packet loss: ssh, mosh and vald --udp"><br><sub><b>25% packet loss</b>: ssh, mosh, <code>vald --udp</code></sub></td>
<td width="50%"><img src="docs/demo/compare-mosh.gif" alt="mosh and vald on the same 500 ms link"><br><sub><b>vs mosh</b> on the same 500 ms link</sub></td>
</tr>
<tr>
<td><img src="docs/demo/roam.gif" alt="the network drops mid-command; vald reconnects"><br><sub><b>Roaming</b>: the network drops, nothing is lost</sub></td>
<td><img src="docs/demo/shell.gif" alt="line mode with remote Tab completion and nvim"><br><sub><b>Line mode</b>: remote Tab completion, history, nvim</sub></td>
</tr>
</table>

<sub>Real recordings. Delay and loss are simulated or emulated by the kernel; see
[how it works](docs/how-it-works.md#how-the-numbers-were-measured).</sub>

## Why

With plain ssh, every key travels to the server and back before you see it. vald shows it
**first**, then lets the real screen confirm it:

- **Line mode** (`vald`): edit the command line locally; remote Tab completion, history,
  and sessions that survive dropped connections.
- **Full-terminal mode** (`vald tty`): a real terminal with mosh-style predictive echo in
  any program. Wrong guesses are never shown, so vim's normal mode and password prompts
  behave exactly as over ssh.
- **UDP mode** (`vald tty --udp`): for terrible networks; lost packets never stall it.

## Install

```sh
brew install generalhannes/tap/vald     # macOS / Linux
yay -S vald                             # Arch (AUR); vald-bin for a prebuilt binary
cargo install --git https://github.com/GeneralHannes/vald
```

## Use

```sh
vald sh me@server              # line-mode shell (no config needed)
vald                           # same, on your default host
vald tty                       # full terminal with predictive echo
vald tty --udp                 # same over UDP, for lossy links
vald run df -h                 # one command, over the shared connection
vald both 'uptime; df -h /'    # here and there at once, output labelled per machine
```

Config: `~/.config/vald/config.toml` ([example](examples/config.toml)):

```toml
default = "linux"
[hosts.linux]
ssh = "me@linux-box.local"
mode = "tty"          # plain `vald` opens your own shell (your zsh, prompt and all)
transport = "udp"     # ...over UDP: survives roaming, best on bad networks
```

## Numbers

Real network, emulated by the kernel: 100 ms round trip, packets dropped at random.

| | ssh | mosh | **vald** |
|---|---|---|---|
| start (cold, to a prompt) | 1321 ms | 1777 ms | **1045 ms** |
| typing, key → screen | 103 ms | 0.1 ms | **0.1 ms** |
| screen age p50 / p99, 10% loss | 113 / 645 ms | 91 / 214 ms | **63 / 94 ms** (`--udp`) |
| screen age p50 / p99, 25% loss | 2018 / 8868 ms | 99 / 325 ms | **65 / 112 ms** (`--udp`) |

On an open connection, a new `vald` session runs its first command in **10 ms**
(ssh: 464 ms with a typical `.zshrc`); cold, **42 ms** on loopback. An idle session
costs **zero** CPU wake-ups. [More numbers and how they were measured.](docs/how-it-works.md)

## vs mosh

[mosh](https://mosh.org) pioneered predictive echo, and vald borrows its central idea.
vald adds: nothing to install on the server (unless you want `--udp`), a faster start,
a fresher screen on lossy links in UDP mode, roaming for line-mode sessions over plain ssh,
and a line-mode shell with remote Tab completion and tools for working across machines.

## Limitations

- Line mode runs commands without a terminal: a command that asks for input (`read`,
  a `y/N` prompt) gets end-of-file. `vald tty` handles those.
- `vald tty` over ssh doesn't survive a dropped connection; `--udp` does.
- `--udp` needs UDP 60001-61000 open on the host and vald there (it copies itself when the
  OS and CPU match). Like mosh it draws in the alternate screen: no native scrollback.
- Unix only (Linux, macOS, BSD). The host needs bash (3.2+ is fine).

## License

[MIT](LICENSE)
