#!/usr/bin/env python3
"""vald's end-to-end tests: `python3 tests/e2e/run.py [oneshot] [line] [tty] [udp]`.

Builds nothing: run `cargo build --release` first (or set VALD=/path/to/vald).
"""
import os, re, signal, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import (ENV, T, VALD, Term, alive, check, cooked_mode_after, drop_connections, editor,
                     is_cooked, kill_udp_servers, limit, results, run, section, sessions_dir, setup,
                     teardown, udp_servers)

PLAIN = "env PS1='TT$ ' bash --norc -i"  # a predictable shell for the full-terminal tests


def oneshot():
    section("one-shot commands")
    rc, out, err, dt = run("run", "echo", "hi")
    check("run echo", rc == 0 and out.strip() == "hi", f"rc={rc} out={out!r} err={err!r}")
    rc, out, err, dt = run("run", "exit 7")
    check("run passes exit code", rc == 7, f"rc={rc}")
    rc, out, err, dt = run("run", "echo", "'a  b'", "\"$HOME\"")
    check("run quoting is the remote shell's", out.strip().startswith("a  b /"), repr(out))
    rc, out, err, dt = run("run", "--", "ls", "-d", "/")
    check("run with -- and flags", rc == 0 and out.strip() == "/", f"{rc} {out!r} {err!r}")
    rc, out, err, dt = run("run", "cat", input="piped in\n")
    check("run forwards stdin", out.strip() == "piped in", repr(out))
    rc, out, err, dt = run("both", "echo x; echo y >&2")
    lines = (out + err).splitlines()
    check("both labels lines from each side",
          sum("x" in l for l in lines) == 2 and sum("y" in l for l in lines) == 2 and any("[vtest]" in l for l in lines),
          repr(lines))
    run("down")
    rc, *_ = run("status")
    check("status when down is non-zero", rc != 0, f"rc={rc}")
    rc, out, err, dt = run("up")
    check("up", rc == 0, f"rc={rc} {err!r}")
    rc, out, err, dt = run("status")
    check("status when up", rc == 0, f"rc={rc} {err!r}")
    rc, out, err, dt = run("run", "true")
    check("shared connection makes run fast", dt < limit(0.3, 1.5), f"{dt:.3f}s")
    print(f"      vald run true, shared connection: {dt * 1000:.0f} ms")
    rc, out, err, dt = run("down")
    check("down", rc == 0, f"rc={rc} {err!r}")
    rc, out, err, dt = run("bench", timeout=90)
    check("bench prints both timings", "fresh" in out and "shared" in out, repr(out + err))
    print("      " + out.strip().replace("\n", "\n      "))
    rc, out, err, dt = run("hosts")
    check("hosts lists the default", "* vtest" in out, repr(out))
    rc, out, err, dt = run("config")
    check("config shows path + example", "vald.toml" in out and "[hosts." in out, repr(out[:80]))
    rc, out, err, dt = run("-H", "ssh://nobody@127.0.0.1:1", "run", "true", timeout=40)
    check("unreachable host fails fast with ssh's error", rc != 0 and dt < 15 and err.strip() != "",
          f"rc={rc} dt={dt:.1f} err={err!r}")
    rc, out, err, dt = run("run", "true", env=dict(ENV, VALD_CONFIG="/nonexistent/x.toml"))
    check("no host configured: helpful error", rc == 2 and "which host" in err, repr(err[:100]))
    for name, text, wanted in [("typo in a key", "defualt = 1\n", "unknown field"),
                               ("typo in a choice", 'transport = "UDP"\n', "unknown variant")]:
        bad = f"{T}/bad.toml"
        open(bad, "w").write(text)
        rc, out, err, dt = run("hosts", env=dict(ENV, VALD_CONFIG=bad))
        check(f"config {name} is reported", rc == 2 and wanted in err, repr(err[:120]))
    rc, out, err, dt = run("--version")
    check("--version", out.startswith("vald "), repr(out))
    rc, out, err, dt = run("sh", input="")
    check("sh without a terminal explains", rc == 2 and "needs a terminal" in err, repr(err))

    section("your ProxyCommand / ProxyJump is respected")
    mark = f"{T}/proxy-was-used"
    rc, out, err, dt = run("-H", "vproxied", "run", "echo", "via-proxy", timeout=40)
    check("host with ProxyCommand connects", rc == 0 and "via-proxy" in out, f"rc={rc} {err!r}")
    check("its ProxyCommand was used (not vald's)", os.path.exists(mark), "")
    run("-H", "vproxied", "down")

    section("fast connect")
    run("down")
    rc, out, err, dt = run("run", "true")
    check("cold run succeeds", rc == 0, err)
    check("cold run is quick", dt < limit(0.08, 1.5), f"{dt * 1000:.0f} ms")
    print(f"      vald run true, cold: {dt * 1000:.0f} ms")


def line():
    ed = editor()
    section("line mode over ssh")
    t = Term(["sh"])
    check("connects and shows prompt", t.wait_for(r"vtest ~ ❯", 20), t.text()[-200:])
    t.type(f"cd {T}/play")
    t.send("\r", 0.5)
    check("cd sticks (prompt dir)", t.wait_for(r"play ❯"), t.text()[-200:])
    t.type("echo héllo 日本 🎉")
    t.send("\r", 0.5)
    check("unicode round trip", t.wait_for("héllo 日本 🎉", 3), t.text()[-200:])
    t.type("false")
    t.send("\r", 0.5)
    check("failed command colours prompt red", "\x1b[31m❯".encode() in t.raw[-400:], "")
    t.type("ls al")
    t.send("\t", 0.6)
    check("Tab: common prefix", t.wait_for(r"ls alp", 3), t.text()[-100:])
    t.send("\t", 0.6)
    check("Tab: lists candidates", t.wait_for(r"alpha\.txt +alpine\.txt", 3), t.text()[-200:])
    t.send("\x15", 0.2)
    t.type("ls Dir")
    t.send("\t", 0.6)
    check("Tab: escapes spaces, adds /", t.wait_for(re.escape("ls Dir\\ With\\ Space/"), 3), t.text()[-200:])
    t.send("\x15", 0.2)
    t.type("whoam")
    t.send("\t", 0.6)
    check("Tab: remote command names", t.wait_for("whoami", 3), t.text()[-100:])
    t.send("\r", 0.6)
    t.type("echo " + "w" * 150)
    t.send("\r", 0.6)
    check("long wrapped line runs", "w" * 80 in t.text().replace("\n", ""), "")
    t.type("ec")
    t.send("\x1b[A", 0.4)
    check("history prefix search", t.wait_for(r"❯ echo w+", 2), t.text()[-120:])
    t.send("\x15", 0.2)
    t.type("sleep 30")
    t.send("\r", 0.5)
    s = time.time()
    t.send("\x03", 0.1)
    ok = t.wait_for(r"play ❯\s*$", 5)
    check("Ctrl-C interrupts a remote command", ok and time.time() - s < 5, f"{time.time() - s:.1f}s")
    t.resize(100, 24)
    t.type("echo $COLUMNS")
    t.send("\r", 0.6)
    check("resize reaches the remote side", t.wait_for(r"\n100\n", 3), t.text()[-120:])
    s = time.time()
    t.type("seq 1 200000")
    t.send("\r", 0.1)
    ok = t.wait_for(r"200000\n.*play ❯", 90)
    check("200k lines of output, then prompt", ok, t.text()[-200:])
    print(f"      200,000 lines in {time.time() - s:.2f}s")
    t.type("read x; echo got:$x")
    t.send("\r", 0.8)
    check("command reading stdin gets EOF, not a hang", t.wait_for("got:", 3), t.text()[-120:])
    t.type("export FOO=bar; alias ll='ls -l'")
    t.send("\r", 0.5)
    t.type("echo $FOO; type ll")
    t.send("\r", 0.6)
    check("export and alias persist", t.wait_for(r"\nbar\n", 3) and "alias" in t.text(), t.text()[-200:])
    if ed:
        if os.path.exists(f"{T}/play/x.txt"):
            os.remove(f"{T}/play/x.txt")
        t.type(f"{ed} x.txt")
        t.send("\r", 3.0)
        check(f"{ed.split()[0]} opens in a real terminal", "~" in t.text(), t.text()[-300:])
        t.send("ihello\x1b", 0.8)
        t.type(":wq")
        t.send("\r", 0.3)
        t.type("cat x.txt")
        t.send("\r", 0.3)
        check("back in line mode after the editor; keys kept", t.wait_for(r"cat x.txt\nhello\n", 8), t.text()[-200:])
    t.type("exit")
    t.send("\r", 1.0)
    check("exit ends the session", not t.alive or t.wait_for(r"closed", 3), t.text()[-100:])
    t.close()

    section("line mode: terminal restored after exit")
    t = Term(cooked_mode_after(f"{VALD} sh"), shell=True)
    t.wait_for("❯", 20)
    t.type("exit")
    t.send("\r", 1.5)
    t.wait_for("END", 5)
    ok, detail = is_cooked(t)
    check("cooked mode restored (icanon echo isig)", ok, detail)
    t.close()

    section("line mode: dropped connection -> reconnect and resume")
    t = Term(["sh"])
    t.wait_for("❯", 20)
    t.type(f"cd {T}/play; export KEEP=still-here")
    t.send("\r", 0.6)
    t.type("(sleep 2; echo printed-while-away) &")
    t.send("\r", 0.5)
    drop_connections()
    check("drop is noticed", t.wait_for("reconnecting", 10), t.text()[-300:])
    t.type("echo typed-offline $KEEP $(basename $PWD)")
    t.send("\r", 0.2)
    check("reconnects", t.wait_for("reconnected to vtest", 20), t.text()[-300:])
    check("output printed while away is replayed", t.wait_for("printed-while-away", 10), t.text()[-300:])
    check("command typed offline runs, in the same shell", t.wait_for("typed-offline still-here play", 10),
          t.text()[-300:])
    t.type("exit")
    t.send("\r", 1.0)
    check("exit ends the session", t.wait_for("closed", 5) or not t.alive, t.text()[-200:])
    t.close()

    section("line mode: typing before the remote shell is ready")
    run("down")
    t = Term(["sh"])
    t.pump(0.05)
    check("prompt shows at once", "~ ❯" in t.text(), t.text()[:100])
    t.send("echo early$((40+2)); pwd\r", 0.05)
    check("command typed during startup runs, in order", t.wait_for(r"early42\n/", 15), t.text()[:300])
    t.send("exit\r", 0.5)
    t.close()

    section("line mode: closing the terminal ends the session on the host")
    sd = sessions_dir()
    before = set(os.listdir(sd)) if os.path.isdir(sd) else set()
    t = Term(["sh"])
    t.wait_for("❯", 20)
    t.pump(1.0)
    new = [d for d in os.listdir(sd) if d not in before and d.endswith(".pid")]
    pid = int(open(f"{sd}/{new[0]}").read()) if len(new) == 1 else None
    check("session files created", pid is not None, str(new))
    os.kill(t.pid, signal.SIGHUP)
    for _ in range(100):
        if pid and not alive(pid) and not os.path.exists(f"{sd}/{new[0]}"):
            break
        time.sleep(0.1)
    check("SIGHUP: the remote shell exits too", pid is not None and not alive(pid), f"pid {pid}")
    check("SIGHUP: the session files are removed", new and not any(f.startswith(new[0][:-4]) for f in os.listdir(sd)),
          str(os.listdir(sd)))
    t.close()

    section("line mode: a newer connection takes over without killing the session")
    t = Term(["sh"])
    t.wait_for("❯", 20)
    t.type("export MARK=kept")
    t.send("\r", 0.8)
    att = sorted((f for f in os.listdir(sd) if f.endswith(".att")), key=lambda f: os.path.getmtime(f"{sd}/{f}"))[-1:]
    for p in map(int, open(f"{sd}/{att[0]}").read().split()):
        try:
            os.kill(p, signal.SIGKILL)
        except ProcessLookupError:
            pass
    check("bridge killed -> reconnects", t.wait_for("reconnected to vtest", 20), t.text()[-200:])
    t.type("echo $MARK")
    t.send("\r", 0.8)
    check("same shell afterwards (not a new session)", t.wait_for(r"\nkept\n", 5) and "has ended" not in t.text(),
          t.text()[-300:])
    t.type("exit")
    t.send("\r", 1.0)
    t.close()


def tty():
    ed = editor()
    section("full-terminal mode over ssh")
    t = Term(["tty", "--", PLAIN])
    check("remote shell prompt", t.wait_for(r"(?m)^TT\$", 20), t.text()[-200:])
    t.type("stty size")
    t.send("\r", 0.6)
    check("remote sees 24x80", t.wait_for("24 80", 3), t.text()[-120:])
    t.resize(100, 30)
    t.pump(0.6)
    t.type("stty size")
    t.send("\r", 0.6)
    check("resize reaches the remote pty", t.wait_for("30 100", 3), t.text()[-120:])
    t.type("sleep 30")
    t.send("\r", 0.4)
    s = time.time()
    t.send("\x03", 0.2)
    ok = t.wait_for(r"\^C\nTT\$", 5)
    check("Ctrl-C interrupts quickly", ok and time.time() - s < limit(1, 3), f"{time.time() - s:.2f}s")
    t.type("printf '\\033[31mred\\033[0m ok\\n'")
    t.send("\r", 0.6)
    check("colours pass through", b"\x1b[31mred" in t.raw, "")
    if ed:
        t.type(f"{ed} y.txt")
        t.send("\r", 3.0)
        check(f"{ed.split()[0]} opens", "~" in t.text(), t.text()[-200:])
        t.send("ihello there\x1b", 0.8)
        t.type(":wq")
        t.send("\r", 1.2)
        t.type("cat y.txt; rm y.txt")
        t.send("\r", 0.6)
        check("editor edit saved", t.wait_for(r"\nhello there\n", 8), t.text()[-200:])
    t.type("exit")
    t.send("\r", 1.5)
    check("exit ends vald tty", not t.alive or t.wait_for("^$", 0.1), "")
    t.close()

    section("tty: a resize while vald is still starting")
    t = Term(["tty", "--", PLAIN])
    t.resize(110, 33)  # at once: before vald can be listening for it
    check("remote shell prompt", t.wait_for(r"(?m)^TT\$", 20), t.text()[-200:])
    t.type("stty size")
    t.send("\r", 0.6)
    check("the remote side gets the size the window settled on", t.wait_for("33 110", 3), t.text()[-120:])
    # the window's size in pixels too: what an image (a fastfetch logo) is scaled to
    t.resize(110, 33, 1540, 990)
    t.pump(0.6)
    t.type("python3 -c 'import fcntl,struct,termios;print(\"px\",*struct.unpack(\"HHHH\",fcntl.ioctl(0,termios.TIOCGWINSZ,bytes(8)))[2:])'")
    t.send("\r", 0.8)
    check("the size in pixels reaches the remote side", t.wait_for("px 1540 990", 3), t.text()[-160:])
    t.type("exit")
    t.send("\r", 1.0)
    t.close()

    section("tty: typing fast and backspacing over a slow link")
    t = Term(["tty", "--", PLAIN], env=dict(ENV, VALD_LAG_MS="150"))
    check("remote shell prompt", t.wait_for(r"(?m)^TT\$", 20), t.text()[-200:])
    t.type("echo ok", gap=0.25)  # learn the round trip; the epoch earns trust
    t.pump(0.5)
    for k in "xyz\x7f\x7f\x7f":  # 15 ms apart, like fast typing: each echo comes back on its own
        t.send(k, 0.015)
    came_back = []
    end = time.time() + 0.8
    while time.time() < end:
        t.pump(0.01)
        line = next((l for l in t.text().splitlines() if l.startswith("TT$ echo ok")), "")
        if any(ch in line[len("TT$ echo ok"):] for ch in "xyz"):
            came_back.append(line)
    check("erased letters never come back on screen", not came_back, came_back[:1])
    t.send("\r", 0.8)
    check("and the command is what was left", t.wait_for(r"\nok\n", 3), t.text()[-120:])
    t.type("exit")
    t.send("\r", 1.0)
    t.close()

    section("tty: terminal restored after exit, and after a dropped connection")
    t = Term(cooked_mode_after(f"{VALD} tty -- \"{PLAIN}\""), shell=True)
    t.wait_for(r"TT\$", 20)
    t.send("exit\r", 1.5)
    t.wait_for("END", 5)
    ok, detail = is_cooked(t)
    check("cooked mode restored after exit", ok, detail)
    t.close()
    t = Term(cooked_mode_after(f"{VALD} tty -- \"{PLAIN}\""), shell=True)
    t.wait_for(r"TT\$", 20)
    if ed:
        t.send(f"{ed}\r", 2.5)
    drop_connections()
    t.wait_for("END", 10)
    ok, detail = is_cooked(t)
    check("dropped connection: vald exits, terminal restored", ok, detail)
    check("dropped connection: left the alternate screen",
          t.raw.rfind(b"\x1b[?1049l") >= t.raw.rfind(b"\x1b[?1049h"), "")
    t.close()


def udp():
    ed = editor()
    PROMPT = "env PS1='U$ ' bash --norc -i"
    section("UDP mode over ssh")
    run("down")
    t = Term(["tty", "--udp", "--", PROMPT])
    check("session starts", t.wait_for(r"(?m)^U\$", 30), t.text()[-200:])
    t.type("echo udp-$((6*7))")
    t.send("\r", 0.6)
    check("command output", t.wait_for("udp-42", 3), t.text()[-200:])
    t.type("stty size")
    t.send("\r", 0.6)
    check("remote sees 24x80", t.wait_for("24 80", 3), t.text()[-120:])
    t.resize(100, 30)
    t.pump(0.6)
    t.type("stty size")
    t.send("\r", 0.8)
    check("resize reaches the host", t.wait_for("30 100", 3), t.text()[-120:])
    t.type("sleep 30")
    t.send("\r", 0.3)
    s = time.time()
    t.send("\x03", 0.2)
    check("Ctrl-C interrupts quickly", t.wait_for(r"\^C", 3) and time.time() - s < limit(1.2, 3),
          f"{time.time() - s:.2f}s")
    if ed:
        t.type(f"{ed} y.txt")
        t.send("\r", 3.0)
        check(f"{ed.split()[0]} opens (terminal queries answered)", "~" in t.text() and "DSR" not in t.text(),
              t.text()[-200:])
        t.send("ihello udp\x1b", 0.8)
        t.type(":wq")
        t.send("\r", 1.2)
        t.type("cat y.txt; rm y.txt")
        t.send("\r", 0.8)
        check("editor edit saved", t.wait_for("hello udp", 5), t.text()[-200:])
    t.type("exit")
    t.send("\r", 2.0)
    check("exit ends the client", not t.alive, "")
    for _ in range(50):
        if udp_servers() == 0:
            break
        time.sleep(0.1)
    check("...and the server", udp_servers() == 0, str(udp_servers()))
    t.close()

    section("UDP mode: escape")
    t = Term(["tty", "--udp", "--", PROMPT])
    t.wait_for(r"(?m)^U\$", 30)
    t.send("\x1e.", 1.0)
    check("Ctrl-^ . quits", not t.alive, t.text()[-200:])
    t.close()
    kill_udp_servers()  # after an escape the server waits for the client to come back

    section("UDP mode: terminal restored")
    t = Term(cooked_mode_after(f"{VALD} tty --udp -- \"{PROMPT}\""), shell=True)
    t.wait_for(r"(?m)^U\$", 30)
    t.send("exit\r", 2.0)
    t.wait_for("END", 5)
    ok, detail = is_cooked(t)
    check("cooked mode restored", ok, detail)
    check("left the alternate screen", t.raw.rfind(b"\x1b[?1049l") > t.raw.rfind(b"\x1b[?1049h"), "")
    t.close()


SUITES = {"oneshot": oneshot, "line": line, "tty": tty, "udp": udp}

if __name__ == "__main__":
    wanted = sys.argv[1:] or list(SUITES)
    print(f"vald: {VALD}\nscratch: {T}\neditor: {editor() or '(none: editor checks skipped)'}")
    setup()
    try:
        for name in wanted:
            SUITES[name]()
    finally:
        teardown()
    failed = [n for n, ok in results if not ok]
    print(f"\n{len(results) - len(failed)} passed, {len(failed)} failed")
    for n in failed:
        print(f"  FAIL {n}")
    sys.exit(1 if failed else 0)
