"""End-to-end test harness for vald: a real sshd, a real ssh, a real terminal.

It starts a throwaway sshd on a free port on 127.0.0.1, with its own host key, user key,
known_hosts and ssh config (nothing in ~/.ssh is touched), then drives vald in a
pseudo-terminal and reads the screen through a terminal emulator (pyte).

Needs: python3 + pyte, OpenSSH (ssh, sshd), bash, a release build of vald.
"""
import os, pty, re, select, shutil, signal, socket, struct, fcntl, subprocess, sys, tempfile, termios, time

import pyte

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
VALD = os.environ.get("VALD", os.path.join(ROOT, "target", "release", "vald"))
STRICT = os.environ.get("VALD_E2E_STRICT") == "1"  # tight timing limits (fast dev box only)
HOME = os.path.expanduser("~")
T = tempfile.mkdtemp(prefix="vald-e2e-")
results = []


def limit(strict, relaxed):
    """A timing limit: tight on a fast dev machine, roomy on shared CI runners."""
    return strict if STRICT else relaxed


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def find_sshd():
    for p in ("/usr/sbin/sshd", "/usr/bin/sshd", shutil.which("sshd") or ""):
        if p and os.path.exists(p):
            return p
    sys.exit("e2e: sshd not found (install openssh-server)")


PORT = free_port()
SSH = shutil.which("ssh") or "/usr/bin/ssh"
SSHD = find_sshd()


def setup():
    os.makedirs(f"{T}/bin")
    os.makedirs(f"{T}/play/Dir With Space")
    for f in ("alpha.txt", "alpine.txt"):
        open(f"{T}/play/{f}", "w").close()
    for k in ("hostkey", "userkey"):
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{T}/{k}"], check=True)
    shutil.copy(f"{T}/userkey.pub", f"{T}/authorized_keys")
    os.chmod(f"{T}/authorized_keys", 0o600)
    user = os.environ.get("USER") or subprocess.run(["id", "-un"], capture_output=True, text=True).stdout.strip()
    with open(f"{T}/sshd_config", "w") as f:
        f.write(f"""Port {PORT}
ListenAddress 127.0.0.1
HostKey {T}/hostkey
AuthorizedKeysFile {T}/authorized_keys
PasswordAuthentication no
KbdInteractiveAuthentication no
PubkeyAuthentication yes
UsePAM no
StrictModes no
PidFile {T}/sshd.pid
LogLevel ERROR
AcceptEnv VALD_*
""")
    common = f"""  HostName 127.0.0.1
  Port {PORT}
  User {user}
  IdentityFile {T}/userkey
  IdentitiesOnly yes
  UserKnownHostsFile {T}/known_hosts
  StrictHostKeyChecking accept-new
  BatchMode yes
"""
    with open(f"{T}/ssh_config", "w") as f:
        f.write(f"Host vtest\n{common}  SetEnv VALD_SERVER_LOG={T}/udp-server.log\n\n")
        # A host with its own ProxyCommand, which vald must leave alone.
        f.write(f"Host vproxied\n{common}  ProxyCommand bash -c 'touch {T}/proxy-was-used; "
                f"exec 3<>/dev/tcp/%h/%p; cat <&3 & exec cat >&3'\n")
    with open(f"{T}/bin/ssh", "w") as f:
        f.write(f'#!/bin/sh\nexec {SSH} -F {T}/ssh_config "$@"\n')
    os.chmod(f"{T}/bin/ssh", 0o755)
    with open(f"{T}/vald.toml", "w") as f:
        f.write('default = "vtest"\n[hosts.vtest]\nssh = "vtest"\n')
    r = subprocess.run([SSHD, "-f", f"{T}/sshd_config", "-E", f"{T}/sshd.log"], capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"e2e: sshd failed to start: {r.stderr}{open(f'{T}/sshd.log').read() if os.path.exists(f'{T}/sshd.log') else ''}")
    for _ in range(50):
        if os.path.exists(f"{T}/sshd.pid"):
            break
        time.sleep(0.05)
    r = subprocess.run(["ssh", "vtest", "echo ready"], env=ENV, capture_output=True, text=True, timeout=30)
    if "ready" not in r.stdout:
        sys.exit(f"e2e: cannot ssh to the test sshd: {r.stderr}")


ENV = dict(os.environ, PATH=f"{T}/bin:" + os.environ["PATH"], VALD_CONFIG=f"{T}/vald.toml",
           XDG_STATE_HOME=f"{T}/state", LANG="C.UTF-8", TERM="xterm-256color")
ENV.pop("VALD_HOST", None)


def sshd_pid():
    return open(f"{T}/sshd.pid").read().strip()


def drop_connections():
    """Kill every connection to the test sshd (a network drop, as far as vald can tell)."""
    subprocess.run(["pkill", "-P", sshd_pid()], capture_output=True)


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def udp_servers():
    """vald __server processes started from ~/.cache/vald/bin."""
    out = subprocess.run(["pgrep", "-f", f"^{HOME}/.cache/vald/bin/"], capture_output=True, text=True).stdout
    return len(out.split())


def kill_udp_servers():
    subprocess.run(["pkill", "-f", f"^{HOME}/.cache/vald/bin/"], capture_output=True)


def sessions_dir():
    return f"{HOME}/.cache/vald/s"


def editor():
    """A full-screen editor to test with, without the user's config."""
    if shutil.which("nvim"):
        return "nvim --clean"
    if shutil.which("vim"):
        return "vim -u NONE -N"
    return None


def teardown():
    subprocess.run([VALD, "down"], env=ENV, capture_output=True)
    subprocess.run([VALD, "-H", "vproxied", "down"], env=ENV, capture_output=True)
    kill_udp_servers()
    try:
        os.kill(int(sshd_pid()), signal.SIGTERM)
    except Exception:
        pass
    shutil.rmtree(T, ignore_errors=True)


def check(name, ok, detail=""):
    results.append((name, bool(ok)))
    print(f"{'PASS' if ok else 'FAIL'}  {name}" + (f"   [{detail}]" if detail and not ok else ""), flush=True)


def section(name):
    print(f"\n== {name}", flush=True)


def run(*args, env=None, timeout=30, input=None):
    t = time.time()
    p = subprocess.run([VALD, *args], env=env or ENV, capture_output=True, text=True, timeout=timeout, input=input)
    return p.returncode, p.stdout, p.stderr, time.time() - t


class Screen(pyte.Screen):
    """pyte, tolerant of private SGR sequences (vim sends ESC[>4;2m for modifyOtherKeys)."""

    def select_graphic_rendition(self, *attrs, private=False, **kwargs):
        if not private:
            super().select_graphic_rendition(*attrs)


class Term:
    """vald running in a pty, its screen rendered by pyte."""

    def __init__(self, argv, cols=80, rows=24, env=None, shell=False):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.environ.clear()
            os.environ.update(env or ENV)
            if shell:
                os.execv("/bin/bash", ["bash", "-c", argv])
            os.execv(VALD, [VALD, *argv])
        self.screen = Screen(cols, rows)
        self.stream = pyte.ByteStream(self.screen)
        # answer status queries (cursor position etc.) the way a real terminal does
        self.screen.write_process_input = lambda d: os.write(self.fd, d.encode())
        self.resize(cols, rows)
        self.raw = b""
        self.alive = True

    def resize(self, cols, rows, xpx=0, ypx=0):
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, xpx, ypx))
        self.screen.resize(rows, cols)

    def pump(self, t=0.2):
        end = time.time() + t
        while time.time() < end:
            r, _, _ = select.select([self.fd], [], [], 0.01)
            if r:
                try:
                    data = os.read(self.fd, 65536)
                except OSError:
                    self.alive = False
                    return
                if not data:
                    self.alive = False
                    return
                self.raw += data
                self.stream.feed(data)

    def send(self, s, t=0.3):
        os.write(self.fd, s.encode() if isinstance(s, str) else s)
        self.pump(t)

    def type(self, s, gap=0.03):
        for ch in s:
            self.send(ch, gap)

    def text(self):
        return "\n".join(l.rstrip() for l in self.screen.display)

    def wait_for(self, pat, t=10):
        end = time.time() + t
        while time.time() < end:
            if re.search(pat, self.text()):
                return True
            self.pump(0.05)
            if not self.alive:
                return bool(re.search(pat, self.text()))
        return False

    def close(self):
        try:
            os.kill(self.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            os.waitpid(self.pid, 0)
        except OSError:
            pass


def cooked_mode_after(cmd):
    """Run `cmd` (a shell snippet using $VALD), then report the terminal's mode."""
    return (f"{cmd}; stty -a | tr ' ' '\\n' | grep -E '^-?(icanon|echo|isig)$' | tr '\\n' ' '; echo END")


def is_cooked(t):
    m = re.search(r"((?:-?\w+ ){3})END", t.text().replace("\n", " "))
    return bool(m) and "-" not in m.group(1), (m.group(1) if m else t.text()[-200:])
